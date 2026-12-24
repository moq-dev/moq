use std::task::Poll;

use super::producer::{Area, scale, unpremultiply};
use super::*;
use crate::Size;

fn at(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

/// A shape of two pixels, told apart by `tint`.
pub(super) fn shape(tint: u8) -> Arc<Shape> {
	Shape::visible(
		Size::new(2, 1),
		vec![tint, 0, 0, 255, 0, 0, 0, 0],
		Hotspot { x: 1, y: 0 },
	)
	.expect("a visible pixel")
}

pub(super) fn pointer(shape: &Arc<Shape>, x: u32) -> Option<Pointer> {
	Some(Pointer {
		shape: shape.clone(),
		position: Position { x, y: 0 },
	})
}

fn next(consumer: &mut Consumer) -> Poll<Option<State>> {
	consumer.poll_next(&kio::Waiter::noop())
}

fn ready(consumer: &mut Consumer) -> State {
	match next(consumer) {
		Poll::Ready(Some(state)) => state,
		other => panic!("no state to read: {other:?}"),
	}
}

#[test]
fn a_late_reader_starts_at_the_current_shape_and_position() {
	let (arrow, beam) = (shape(1), shape(2));
	let producer = Producer::new(at(0), pointer(&arrow, 1));
	producer.update(at(10), pointer(&beam, 2));
	producer.update(at(20), pointer(&beam, 3));

	let mut late = producer.consume();
	let state = ready(&mut late);
	assert_eq!((state.timestamp, state.pointer), (at(20), pointer(&beam, 3)));
	assert!(next(&mut late).is_pending());
	assert_eq!(late.state().pointer, pointer(&beam, 3));
}

#[test]
fn changes_coalesce_and_a_still_pointer_wakes_nobody() {
	let arrow = shape(1);
	let producer = Producer::new(at(0), None);
	let mut consumer = producer.consume();
	assert_eq!(ready(&mut consumer).pointer, None);

	producer.update(at(10), pointer(&arrow, 1));
	producer.update(at(20), None);
	producer.update(at(30), pointer(&arrow, 1));
	assert_eq!(ready(&mut consumer).timestamp, at(30));

	// An equal shape in another allocation is no change either.
	producer.update(at(40), pointer(&shape(1), 1));
	assert!(next(&mut consumer).is_pending());
	assert_eq!(consumer.state().timestamp, at(30));

	// A pointer that went and came back between two reads still counts.
	producer.update(at(50), None);
	producer.update(at(60), pointer(&arrow, 1));
	assert_eq!(ready(&mut consumer).timestamp, at(60));
}

#[test]
fn the_last_state_is_read_before_the_end() {
	let producer = Producer::new(at(0), None);
	let mut consumer = producer.consume();
	assert_eq!(ready(&mut consumer).timestamp, at(0));
	producer.update(at(10), pointer(&shape(1), 1));
	drop(producer);
	assert_eq!(ready(&mut consumer).timestamp, at(10));
	assert!(matches!(next(&mut consumer), Poll::Ready(None)));
}

#[test]
fn a_shape_is_named_by_its_content() {
	let size = Size::new(2, 1);
	let pixels = vec![1, 0, 0, 255, 0, 0, 0, 0];
	let arrow = shape(1);
	assert_eq!(arrow.id(), shape(1).id());
	assert_ne!(arrow.id(), shape(2).id());
	let moved = Shape::visible(size, pixels.clone(), Hotspot { x: 0, y: 0 }).unwrap();
	assert_ne!(arrow.id(), moved.id());
	let turned = Shape::visible(Size::new(1, 2), pixels, Hotspot { x: 1, y: 0 }).unwrap();
	assert_ne!(arrow.id(), turned.id());
}

#[test]
fn a_shape_with_nothing_to_show_is_hidden() {
	let hotspot = Hotspot { x: 0, y: 0 };
	assert!(Shape::visible(Size::new(0, 0), Vec::new(), hotspot).is_none());
	assert!(Shape::visible(Size::new(2, 1), vec![9, 9, 9, 0, 0, 0, 0, 0], hotspot).is_none());
	assert!(Shape::visible(Size::new(2, 1), vec![0, 0, 0, 0, 0, 0, 0, 1], hotspot).is_some());
}

#[test]
fn a_position_is_a_pixel_of_the_frame() {
	let frame = Size::new(4, 2);
	assert_eq!(Position::within(0, 0, frame), Some(Position { x: 0, y: 0 }));
	assert_eq!(Position::within(3, 1, frame), Some(Position { x: 3, y: 1 }));
	for (x, y) in [
		(-1, 0),
		(0, -1),
		(4, 0),
		(0, 2),
		(i64::MAX, 0),
		(i64::from(u32::MAX) + 1, 0),
	] {
		assert_eq!(Position::within(x, y, frame), None, "{x},{y}");
	}
}

#[test]
fn a_desktop_point_maps_through_the_captured_area() {
	// A display left of the main one, captured at half its size.
	let area = Area {
		x: -1920.0,
		y: 100.0,
		width: 1920.0,
		height: 1080.0,
	};
	let frame = Size::new(960, 540);
	assert_eq!(area.position(-1920.0, 100.0, frame), Some(Position { x: 0, y: 0 }));
	assert_eq!(area.position(-0.5, 1179.5, frame), Some(Position { x: 959, y: 539 }));
	assert_eq!(area.position(-1000.0, 300.0, frame), Some(Position { x: 460, y: 100 }));
	for (x, y) in [(0.0, 100.0), (-1920.5, 100.0), (-1.0, 99.5), (-1.0, 1180.0)] {
		assert_eq!(area.position(x, y, frame), None, "{x},{y}");
	}
	let empty = Area { width: 0.0, ..area };
	assert_eq!(empty.position(-1920.0, 100.0, frame), None);
}

#[test]
fn unpremultiplied_color_blends_back_to_the_original() {
	let mut pixels = vec![128, 64, 0, 128, 7, 7, 7, 0, 10, 20, 30, 255, 200, 1, 0, 100];
	unpremultiply(&mut pixels);
	assert_eq!(
		pixels,
		// The last pixel is brighter than its alpha allows, so it clamps.
		[255, 128, 0, 128, 0, 0, 0, 0, 10, 20, 30, 255, 255, 3, 0, 100]
	);
}

#[test]
fn a_scaled_shape_keeps_its_color_at_a_transparent_edge() {
	let (from, to) = (Size::new(4, 2), Size::new(2, 1));
	let row = [[200, 100, 50, 255], [200, 100, 50, 255], [0, 0, 0, 0], [0, 0, 0, 0]].concat();
	let scaled = scale([row.clone(), row].concat(), from, to).unwrap();
	let (pixels, _) = scaled.as_chunks::<4>();
	assert_eq!(pixels.len(), 2);
	assert!(pixels[0][3] > pixels[1][3], "{pixels:?}");
	for pixel in pixels.iter().filter(|pixel| pixel[3] > 0) {
		// One step of a premultiplied channel is this many of a straight one.
		let step = 255u8.div_ceil(pixel[3]);
		for (actual, expected) in pixel.iter().zip([200u8, 100, 50]) {
			assert!(actual.abs_diff(expected) <= step, "{pixels:?}");
		}
	}
	let same = vec![1, 2, 3, 4];
	assert_eq!(scale(same.clone(), Size::new(1, 1), Size::new(1, 1)).unwrap(), same);
}

/// The box around the pixels that `shows`, as left, top, right, bottom.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn bounds(size: Size, shows: impl Fn(u32, u32) -> bool) -> Option<[u32; 4]> {
	(0..size.height)
		.flat_map(|y| (0..size.width).map(move |x| (x, y)))
		.filter(|(x, y)| shows(*x, *y))
		.fold(None, |bounds, (x, y)| {
			let [left, top, right, bottom] = bounds.unwrap_or([x, y, x, y]);
			Some([left.min(x), top.min(y), right.max(x), bottom.max(y)])
		})
}

/// Assert that `pointer` covers the pixels that `drawn`, a frame with the cursor
/// in it, changes in `bare`, the same frame without. Changes far from the
/// pointer belong to the desktop.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(in crate::capture) fn assert_reported_where_drawn(bare: &crate::Frame, drawn: &crate::Frame, pointer: &Pointer) {
	let size = bare.size();
	assert_eq!(drawn.size(), size);
	let rgba = |frame: &crate::Frame| {
		let rgba = frame.surface.to_rgba(&crate::convert::Config::default()).unwrap();
		assert_eq!(rgba.stride(), rgba.width() as usize * 4);
		rgba
	};
	let (bare, drawn) = (rgba(bare), rgba(drawn));
	let (image, hotspot) = (pointer.shape.image(), pointer.shape.hotspot());
	let near = |value: u32, center: u32, reach: u32| value.abs_diff(center) <= 2 * reach;
	let changed = bounds(size, |x, y| {
		let index = (y * size.width + x) as usize * 4;
		near(x, pointer.position.x, image.width())
			&& near(y, pointer.position.y, image.height())
			&& (index..index + 3).any(|index| bare.data()[index].abs_diff(drawn.data()[index]) > 40)
	})
	.expect("the drawn cursor shows");

	let [left, top, right, bottom] = bounds(image.size(), |x, y| {
		image.data()[(y * image.width() + x) as usize * 4 + 3] > 128
	})
	.unwrap();
	let x = |x: u32| (pointer.position.x + x).strict_sub_signed(hotspot.x);
	let y = |y: u32| (pointer.position.y + y).strict_sub_signed(hotspot.y);
	let reported = [x(left), y(top), x(right), y(bottom)];
	eprintln!("{size}: drawn {changed:?}, reported {reported:?}");
	// 4:2:0 halves the color resolution, which blurs an edge by two pixels.
	for (changed, reported) in changed.into_iter().zip(reported) {
		assert!(
			changed.abs_diff(reported) <= 2,
			"drawn {changed:?}, reported {reported:?}"
		);
	}
}

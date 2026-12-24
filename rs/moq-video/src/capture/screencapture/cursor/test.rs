use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use objc2::AnyThread as _;
use objc2_app_kit::NSImage;
use objc2_core_graphics::{CGBitmapContextCreateImage, CGWarpMouseCursorPosition};

use super::super::ensure_screen_access;
use super::*;
use crate::Frame;
use crate::capture::cursor::test::assert_reported_where_drawn;
use crate::capture::cursor::{Consumer, State};
use crate::capture::{self, Config, Cursor, DisplaySelection, Source, Stream};

const FRAME: Size = Size { width: 100, height: 60 };

fn rectangle(x: f64, y: f64, width: f64, height: f64) -> CGRect {
	CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

fn at(layout: Layout, x: f64, y: f64) -> Option<(u32, u32)> {
	// The source sits on a display left of the main one.
	let position = layout.position(CGPoint::new(-300.0, 20.0), CGPoint::new(x, y), FRAME)?;
	Some((position.x, position.y))
}

#[test]
fn a_position_counts_frame_pixels_from_the_source() {
	let layout = Layout::new(rectangle(0.0, 0.0, 100.0, 60.0), 1.0, 1.0).unwrap();
	assert_eq!(at(layout, -300.0, 20.0), Some((0, 0)));
	assert_eq!(at(layout, -200.1, 79.9), Some((99, 59)));
	assert_eq!(at(layout, -300.1, 20.0), None);
	assert_eq!(at(layout, -200.0, 20.0), None);
	assert_eq!(at(layout, -300.0, 80.0), None);
}

/// A 200x120 point window on a Retina display, whose capture is half that size:
/// ScreenCaptureKit counts the frame in points of two pixels each.
#[test]
fn a_position_follows_the_scale_of_a_retina_display() {
	let layout = Layout::new(rectangle(0.0, 0.0, 50.0, 30.0), 0.25, 2.0).unwrap();
	assert_eq!(layout.zoom, 0.5);
	assert_eq!(at(layout, -298.0, 24.0), Some((1, 2)));
	assert_eq!(at(layout, -100.5, 139.5), Some((99, 59)));
	assert_eq!(at(layout, -100.0, 139.5), None);
}

/// A source that no longer fills the frame leaves a border, which shows no pointer.
#[test]
fn a_position_skips_the_border_around_the_source() {
	let layout = Layout::new(rectangle(20.0, 0.0, 60.0, 60.0), 0.5, 1.0).unwrap();
	assert_eq!(at(layout, -300.0, 20.0), Some((20, 0)));
	assert_eq!(at(layout, -181.0, 20.0), Some((79, 0)));
	assert_eq!(at(layout, -301.0, 20.0), None);
	assert_eq!(at(layout, -180.0, 20.0), None);
}

#[test]
fn a_layout_without_a_scale_is_refused() {
	let content = rectangle(0.0, 0.0, 100.0, 60.0);
	assert!(Layout::new(content, 0.0, 2.0).is_none());
	assert!(Layout::new(content, 1.0, f64::NAN).is_none());
}

/// A cursor of `rows` of premultiplied RGBA pixels, one point each.
fn cursor(rows: &[[[u8; 4]; 3]], hotspot: CGPoint) -> Retained<NSCursor> {
	let mut pixels = rows.as_flattened().as_flattened().to_vec();
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
	// SAFETY: `pixels` holds these rows, and outlives the context.
	let context = unsafe {
		CGBitmapContextCreate(
			pixels.as_mut_ptr().cast(),
			3,
			rows.len(),
			8,
			12,
			space.as_deref(),
			CGImageAlphaInfo::PremultipliedLast.0,
		)
	};
	let image = CGBitmapContextCreateImage(context.as_deref()).unwrap();
	let size = CGSize::new(3.0, rows.len() as f64);
	let image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
	NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, hotspot)
}

#[test]
fn a_shape_has_the_pixels_of_its_cursor() {
	let rows = [
		[[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 0, 0]],
		[[0, 0, 255, 255], [0, 0, 0, 0], [0, 0, 64, 128]],
	];
	let cursor = cursor(&rows, CGPoint::new(2.0, 1.0));
	let once = shape(&cursor, 1.0).unwrap().expect("a cursor that shows");
	assert_eq!(once.image().size(), Size::new(3, 2));
	assert_eq!(once.hotspot(), Hotspot { x: 2, y: 1 });
	let expected = [
		[[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 0, 0]],
		[[0, 0, 255, 255], [0, 0, 0, 0], [0, 0, 128, 128]],
	];
	assert_eq!(once.image().data(), expected.as_flattened().as_flattened());
	assert_eq!(shape(&cursor, 1.0).unwrap(), Some(once), "the same pixels, another id");

	let twice = shape(&cursor, 2.0).unwrap().expect("a cursor that shows");
	assert_eq!(twice.image().size(), Size::new(6, 4));
	assert_eq!(twice.hotspot(), Hotspot { x: 4, y: 2 });
}

#[test]
fn a_transparent_cursor_has_no_shape() {
	assert_eq!(shape(&cursor(&[[[0; 4]; 3]], CGPoint::ZERO), 1.0).unwrap(), None);
}

/// Puts the pointer back when dropped.
struct Mouse(CGPoint);

impl Mouse {
	fn borrow() -> Self {
		Self(location().unwrap())
	}

	fn warp(&self, to: CGPoint) {
		assert_eq!(CGWarpMouseCursorPosition(to).0, 0);
	}
}

impl Drop for Mouse {
	fn drop(&mut self) {
		let _ = CGWarpMouseCursorPosition(self.0);
	}
}

/// A still window of another application, which sets its own cursor.
struct TestWindow {
	process: Child,
	id: CGWindowID,
}

impl TestWindow {
	fn open(cursor: &str) -> Self {
		let mut process = Command::new("osascript")
			.args(["-l", "JavaScript", "-e", include_str!("window.js"), cursor])
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
		let mut id = String::new();
		BufReader::new(process.stdout.take().unwrap())
			.read_line(&mut id)
			.unwrap();
		let id = id.trim().parse().expect("the window's number");
		Self { process, id }
	}

	fn source(&self) -> Source {
		Source::Window(self.id.to_string())
	}

	/// The point `x`, `y` from its top-left corner.
	fn point(&self, x: f64, y: f64) -> CGPoint {
		let origin = Target::Window(self.id).origin().expect("an open window");
		CGPoint::new(origin.x + x, origin.y + y)
	}
}

impl Drop for TestWindow {
	fn drop(&mut self) {
		let _ = self.process.kill();
		let _ = self.process.wait();
	}
}

async fn open(source: &Source, width: Option<u32>, cursor: Cursor) -> (Stream, Frame) {
	let config = Config {
		source: source.clone(),
		width,
		cursor,
		..Default::default()
	};
	let mut stream = capture::open(&config).await.expect("open ScreenCaptureKit");
	let frame = stream.read().await.unwrap().expect("a first frame");
	(stream, frame)
}

/// The first state that `matches`.
async fn state(cursor: &mut Consumer, matches: impl Fn(&State) -> bool) -> State {
	kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			let state = cursor.next().await.expect("the capture is live");
			if matches(&state) {
				return state;
			}
		}
	})
	.await
	.expect("the cursor was never reported so")
}

/// The reported pointer covers the pixels that a drawn one changes, over a
/// window and the display, at the frame's own size and scaled down.
#[tokio::test]
#[ignore = "moves the mouse of an unlocked Mac that may record its screen; run by just rs macos-cursor"]
async fn screen_cursor_is_reported_where_it_would_be_drawn() {
	ensure_screen_access().await.unwrap();
	let window = TestWindow::open("arrowCursor");
	let mouse = Mouse::borrow();
	mouse.warp(window.point(130.0, 170.0));
	for source in [window.source(), Source::Display(DisplaySelection::default())] {
		for width in [None, Some(300)] {
			let (stream, bare) = open(&source, width, Cursor::Separate).await;
			let pointer = stream.cursor().unwrap().state().pointer.expect("a visible pointer");
			let (_, drawn) = open(&source, width, Cursor::Drawn).await;
			assert_reported_where_drawn(&bare, &drawn, &pointer);
		}
	}
}

#[tokio::test]
#[ignore = "moves the mouse of an unlocked Mac that may record its screen; run by just rs macos-cursor"]
async fn screen_cursor_follows_the_pointer_and_leaves_with_it() {
	ensure_screen_access().await.unwrap();
	let window = TestWindow::open("arrowCursor");
	let mouse = Mouse::borrow();
	mouse.warp(window.point(130.0, 170.0));
	let (stream, _) = open(&window.source(), None, Cursor::Separate).await;
	let mut cursor = stream.cursor().unwrap();
	let first = state(&mut cursor, |state| state.pointer.is_some())
		.await
		.pointer
		.unwrap();

	mouse.warp(window.point(170.0, 145.0));
	let moved = state(&mut cursor, |state| {
		state
			.pointer
			.as_ref()
			.is_some_and(|pointer| pointer.position != first.position)
	})
	.await
	.pointer
	.unwrap();
	assert_eq!(moved.shape, first.shape);
	assert_eq!(moved.position.x, first.position.x + 40);
	assert_eq!(moved.position.y, first.position.y - 25);

	mouse.warp(window.point(-20.0, 145.0));
	state(&mut cursor, |state| state.pointer.is_none()).await;

	drop(stream);
	while cursor.next().await.is_some() {}
}

#[tokio::test]
#[ignore = "moves the mouse of an unlocked Mac that may record its screen; run by just rs macos-cursor"]
async fn screen_cursor_takes_the_shape_another_application_sets() {
	ensure_screen_access().await.unwrap();
	let mouse = Mouse::borrow();
	let (stream, _) = open(&Source::Display(DisplaySelection::default()), None, Cursor::Separate).await;
	let mut cursor = stream.cursor().unwrap();
	let over = |name| {
		let window = TestWindow::open(name);
		mouse.warp(window.point(130.0, 170.0));
		window
	};
	let shape = |state: &State| state.pointer.as_ref().map(|pointer| pointer.shape.clone());

	let window = over("arrowCursor");
	let arrow = shape(&state(&mut cursor, |state| state.pointer.is_some()).await);
	drop(window);
	let window = over("crosshairCursor");
	let crosshair = shape(&state(&mut cursor, |state| ![&None, &arrow].contains(&&shape(state))).await);
	eprintln!("{arrow:?}, {crosshair:?}");
	drop(window);
	let window = over("hidden");
	state(&mut cursor, |state| state.pointer.is_none()).await;
	drop(window);
	let _window = over("arrowCursor");
	state(&mut cursor, |state| shape(state) == arrow).await;
}

//! The pointer against a real X server. It moves the pointer, so run it on a
//! virtual one: `just rs x11-cursor`.

use x11rb::protocol::xproto::{
	AtomEnum, ChangeGCAux, ChangeWindowAttributesAux, CreateGCAux, CreateWindowAux, Cursor as XCursor, PropMode,
	Rectangle, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use super::super::{Capture, Target};
use super::*;
use crate::capture::cursor::{Consumer, State};
use crate::capture::{self, Config, Cursor, DisplaySelection, Source, Stream};

/// A `size` pixels square cursor pointing at its middle, black but for the
/// `color` in its top left quarter, so a flipped image would show.
fn cursor(connection: &RustConnection, root: Window, size: u16, (red, green, blue): (u16, u16, u16)) -> XCursor {
	// Core cursors take two bitmaps: which pixels show, and which are colored.
	let bitmap = |set: u16| {
		let pixmap = connection.generate_id().unwrap();
		connection.create_pixmap(1, pixmap, root, size, size).unwrap();
		let gc = connection.generate_id().unwrap();
		connection
			.create_gc(gc, pixmap, &CreateGCAux::new().foreground(0))
			.unwrap();
		for (foreground, side) in [(0, size), (1, set)] {
			connection
				.change_gc(gc, &ChangeGCAux::new().foreground(foreground))
				.unwrap();
			let square = Rectangle {
				x: 0,
				y: 0,
				width: side,
				height: side,
			};
			connection.poly_fill_rectangle(pixmap, gc, &[square]).unwrap();
		}
		pixmap
	};
	let (shown, colored) = (bitmap(size), bitmap(size / 2));
	let cursor = connection.generate_id().unwrap();
	connection
		.create_cursor(cursor, colored, shown, red, green, blue, 0, 0, 0, size / 2, size / 2)
		.unwrap()
		.check()
		.unwrap();
	cursor
}

/// A client drawing what the capture under test sees.
struct Desktop {
	connection: RustConnection,
	root: Window,
	window: Window,
	red: XCursor,
	blue: XCursor,
}

/// Where the test window is on the root, and its size.
const WINDOW: (i16, i16, u16, u16) = (100, 50, 200, 120);

impl Desktop {
	fn open() -> Self {
		let (connection, screen) = connect().expect("a dedicated X server");
		assert!(
			connection.extension_information(XWAYLAND).unwrap().is_none(),
			"this moves the pointer, so it needs a virtual X server"
		);
		let screen = &connection.setup().roots[screen];
		let root = screen.root;
		let (depth, visual) = (screen.root_depth, screen.root_visual);
		let red = cursor(&connection, root, 16, (u16::MAX, 0, 0));
		let blue = cursor(&connection, root, 24, (0, 0, u16::MAX));
		let window = connection.generate_id().unwrap();
		let (x, y, width, height) = WINDOW;
		connection
			.create_window(
				depth,
				window,
				root,
				x,
				y,
				width,
				height,
				0,
				WindowClass::INPUT_OUTPUT,
				visual,
				&CreateWindowAux::new()
					.override_redirect(1)
					.background_pixel(0x0040_8020)
					.cursor(red),
			)
			.unwrap();
		connection
			.change_property8(
				PropMode::REPLACE,
				window,
				AtomEnum::WM_NAME,
				AtomEnum::STRING,
				b"cursor test",
			)
			.unwrap();
		connection.map_window(window).unwrap().check().unwrap();
		Self {
			connection,
			root,
			window,
			red,
			blue,
		}
	}

	/// Put the pointer at `x`, `y` on the root.
	fn warp(&self, x: i16, y: i16) {
		self.connection
			.warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x, y)
			.unwrap()
			.check()
			.unwrap();
	}

	fn set_cursor(&self, cursor: XCursor) {
		self.connection
			.change_window_attributes(self.window, &ChangeWindowAttributesAux::new().cursor(cursor))
			.unwrap()
			.check()
			.unwrap();
	}

	fn config(&self, cursor: Cursor, source: Source) -> Config {
		Config {
			source,
			cursor,
			..Default::default()
		}
	}

	fn window(&self) -> Source {
		Source::Window(format!("x11:{}", self.window))
	}
}

/// Read states until `wanted` holds. A late one is a missed change, which the
/// test runner's timeout reports.
async fn until(cursor: &mut Consumer, wanted: impl Fn(&State) -> bool) -> State {
	loop {
		let state = cursor.next().await.expect("the capture is live");
		if wanted(&state) {
			return state;
		}
	}
}

fn position(state: &State) -> Option<(u32, u32)> {
	state
		.pointer
		.as_ref()
		.map(|pointer| (pointer.position.x, pointer.position.y))
}

async fn open(desktop: &Desktop, source: Source) -> (Stream, Consumer) {
	let stream = capture::open(&desktop.config(Cursor::Separate, source)).await.unwrap();
	let cursor = stream.cursor().expect("a separate cursor");
	(stream, cursor)
}

#[tokio::test]
#[ignore = "moves the pointer of an X server; run by just rs x11-cursor"]
async fn x11_cursor_follows_the_pointer_over_a_window() {
	let desktop = Desktop::open();
	desktop.warp(110, 70);
	let (mut stream, mut cursor) = open(&desktop, desktop.window()).await;

	let red = cursor.next().await.unwrap();
	assert_eq!(position(&red), Some((10, 20)));
	let red = red.pointer.unwrap().shape;
	assert_eq!(
		(red.image().size(), red.hotspot()),
		(Size::new(16, 16), Hotspot { x: 8, y: 8 })
	);
	assert_eq!(red.image().data()[..4], [255, 0, 0, 255]);
	assert_eq!(red.image().data()[15 * 4..16 * 4], [0, 0, 0, 255]);

	// A warp moves the pointer without any input event.
	desktop.warp(299, 169);
	let state = until(&mut cursor, |state| position(state) == Some((199, 119))).await;
	assert_eq!(state.pointer.unwrap().shape, red);
	desktop.warp(300, 169);
	until(&mut cursor, |state| state.pointer.is_none()).await;

	// Each shape keeps its id when it returns.
	desktop.warp(150, 100);
	until(&mut cursor, |state| position(state) == Some((50, 50))).await;
	desktop.set_cursor(desktop.blue);
	let named = |id: u64| move |state: &State| state.pointer.as_ref().is_some_and(|pointer| pointer.shape.id() == id);
	let blue = until(&mut cursor, |state| !named(red.id())(state))
		.await
		.pointer
		.unwrap();
	assert_eq!(blue.shape.image().size(), Size::new(24, 24));
	assert_eq!((blue.position.x, blue.position.y), (50, 50));
	desktop.set_cursor(desktop.red);
	until(&mut cursor, named(red.id())).await;

	// A minimized window has no pointer over it, wherever the pointer is.
	desktop
		.connection
		.unmap_window(desktop.window)
		.unwrap()
		.check()
		.unwrap();
	until(&mut cursor, |state| state.pointer.is_none()).await;
	desktop.connection.map_window(desktop.window).unwrap().check().unwrap();
	until(&mut cursor, |state| position(state) == Some((50, 50))).await;

	// Losing the window ends the report with its capture.
	desktop
		.connection
		.destroy_window(desktop.window)
		.unwrap()
		.check()
		.unwrap();
	while cursor.next().await.is_some() {}
	let error = loop {
		match stream.read().await {
			Ok(frame) => assert!(frame.is_some(), "a destroyed window looked reopenable"),
			Err(error) => break error,
		}
	};
	assert!(matches!(error, Error::SourceUnavailable(_)), "{error}");
}

/// Named, since the main display is refused where the tests' desktop is Wayland.
fn display() -> Source {
	let (connection, screen) = connect().expect("a dedicated X server");
	let root = connection.setup().roots[screen].root;
	let monitor = monitors(&connection, root)
		.expect("a display")
		.into_iter()
		.next()
		.expect("a display");
	Source::Display(DisplaySelection::new(monitor.id()))
}

/// Drawing the reported shape at the reported position over the bare frame
/// gives the frame the server's cursor would have been drawn into.
#[tokio::test]
#[ignore = "moves the pointer of an X server; run by just rs x11-cursor"]
async fn x11_cursor_redraws_what_drawn_shows() {
	let desktop = Desktop::open();
	desktop.warp(150, 100);
	let (_stream, cursor) = open(&desktop, display()).await;
	let pointer = cursor.state().pointer.expect("a pointer on the display");
	assert_eq!((pointer.position.x, pointer.position.y), (150, 100));

	let frame = |cursor| {
		let mut capture = Capture::open(&desktop.config(cursor, display()), Target::Display(None)).unwrap();
		assert!(matches!(capture.read().unwrap(), super::super::pump::Read::Frame(_)));
		(capture.rgb.clone(), capture.width as usize)
	};
	let (drawn, width) = frame(Cursor::Drawn);
	let (mut redrawn, _) = frame(Cursor::Separate);
	assert_ne!(drawn, redrawn);
	assert_eq!(redrawn, frame(Cursor::Hidden).0);

	let image = pointer.shape.image();
	let hotspot = pointer.shape.hotspot();
	for (index, pixel) in image.data().as_chunks::<4>().0.iter().enumerate() {
		let x = pointer.position.x as usize - hotspot.x as usize + index % image.width() as usize;
		let y = pointer.position.y as usize - hotspot.y as usize + index / image.width() as usize;
		let target = &mut redrawn[(y * width + x) * 3..][..3];
		let alpha = u16::from(pixel[3]);
		for (target, source) in target.iter_mut().zip(pixel) {
			*target = ((u16::from(*source) * alpha + u16::from(*target) * (255 - alpha) + 127) / 255) as u8;
		}
	}
	assert_eq!(drawn, redrawn);
}

/// The server resets once its last client leaves, and nobody has shown it a
/// cursor since.
#[tokio::test]
#[ignore = "moves the pointer of an X server; run by just rs x11-cursor"]
async fn x11_cursor_opens_on_a_fresh_server() {
	let config = Config {
		source: display(),
		cursor: Cursor::Separate,
		..Default::default()
	};
	let stream = capture::open(&config).await.unwrap();
	assert!(stream.cursor().is_some());
}

/// XFixes reports no pixels until a client sets a cursor.
#[test]
fn an_empty_cursor_is_hidden_at_any_scale() {
	let image = GetCursorImageReply::default();
	let native = Size::new(1280, 720);
	assert!(shape(&image, native, native).unwrap().is_none());
	assert!(shape(&image, native, Size::new(320, 180)).unwrap().is_none());
}

#[test]
fn premultiplied_argb_words_become_straight_rgba() {
	let image = GetCursorImageReply {
		width: 3,
		height: 1,
		xhot: 2,
		yhot: 0,
		cursor_image: vec![0x8080_4000, 0, 0xff01_0203],
		..Default::default()
	};
	let size = Size::new(image.width.into(), image.height.into());
	let shape = shape(&image, size, size).unwrap().unwrap();
	assert_eq!(shape.image().data(), [255, 128, 0, 128, 0, 0, 0, 0, 1, 2, 3, 255]);
	assert_eq!(shape.hotspot(), Hotspot { x: 2, y: 0 });
}

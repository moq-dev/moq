use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, GdiFlush, HGDIOBJ, SelectObject};
use windows::Win32::UI::WindowsAndMessaging::{
	DI_NORMAL, DrawIconEx, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENS, IDC_WAIT,
	LoadCursorW, SetCursorPos, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use super::super::tests::{Mouse, TestWindow, next};
use super::*;
use crate::Frame;
use crate::capture::cursor::test::assert_reported_where_drawn;
use crate::capture::{self, Config, Cursor, Stream};

/// `cursor` over a solid `background`, both BGR, as Windows draws it.
fn drawn(cursor: HCURSOR, size: Size, background: [u8; 3]) -> Vec<[u8; 4]> {
	let info = BITMAPINFO {
		bmiHeader: BITMAPINFOHEADER {
			biSize: size_of::<BITMAPINFOHEADER>() as u32,
			biWidth: size.width as i32,
			biHeight: -(size.height as i32),
			biPlanes: 1,
			biBitCount: 32,
			biCompression: BI_RGB.0,
			..Default::default()
		},
		..Default::default()
	};
	let len = size.width as usize * size.height as usize;
	let [b, g, r] = background;
	// SAFETY: the section holds `len` 32-bit pixels, and is freed only after
	// they are copied out and the context that selected it is gone.
	unsafe {
		let context = CreateCompatibleDC(None);
		let mut bits = std::ptr::null_mut();
		let bitmap = CreateDIBSection(Some(context), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
		let previous: HGDIOBJ = SelectObject(context, bitmap.into());
		std::slice::from_raw_parts_mut(bits.cast::<[u8; 4]>(), len).fill([b, g, r, 0]);
		let (width, height) = (size.width as i32, size.height as i32);
		DrawIconEx(context, 0, 0, HICON(cursor.0), width, height, 0, None, DI_NORMAL).unwrap();
		let _ = GdiFlush();
		let pixels = std::slice::from_raw_parts(bits.cast::<[u8; 4]>(), len).to_vec();
		SelectObject(context, previous);
		let _ = DeleteDC(context);
		let _ = DeleteObject(bitmap.into());
		pixels
	}
}

/// Every system cursor decodes to what Windows draws, but for the pixels that
/// invert the screen.
#[test]
fn system_cursors_look_as_windows_draws_them() {
	let background = [30, 20, 200];
	for name in [
		IDC_ARROW,
		IDC_IBEAM,
		IDC_WAIT,
		IDC_CROSS,
		IDC_HAND,
		IDC_NO,
		IDC_SIZEALL,
		IDC_SIZENS,
	] {
		// SAFETY: system cursors are shared, so nothing frees them.
		let cursor = unsafe { LoadCursorW(None, name) }.unwrap();
		let icon = Icon::read(cursor).unwrap().expect("a live cursor");
		let Size { width, height } = icon.size;
		assert!(icon.hotspot.0 < width && icon.hotspot.1 < height, "{:?}", icon.hotspot);
		let drawn = drawn(cursor, icon.size, background);
		let inverted = |pixel: &[u8; 4]| pixel.iter().zip(background).all(|(shown, under)| *shown == 255 - under);
		let mut visible = 0;
		let mut flipped = 0;
		for (index, (ours, drawn)) in icon.pixels.as_chunks::<4>().0.iter().zip(&drawn).enumerate() {
			visible += usize::from(ours[3] != 0);
			if inverted(drawn) {
				flipped += 1;
				assert_eq!(*ours, [0, 0, 0, 255], "{name:?} pixel {index}");
				continue;
			}
			// The outline around those pixels is ours alone.
			if *ours == [255; 4] && drawn[..3] == background {
				continue;
			}
			let alpha = u32::from(ours[3]);
			for (channel, under) in background.into_iter().enumerate() {
				let blended = (u32::from(ours[2 - channel]) * alpha + u32::from(under) * (255 - alpha)) / 255;
				assert!(
					blended.abs_diff(u32::from(drawn[channel])) <= 2,
					"{name:?} pixel {index}: {ours:?} is not {drawn:?}"
				);
			}
		}
		assert!(visible > 0, "{name:?} shows nothing");
		eprintln!("{name:?}: {width}x{height}, {visible} pixels shown, {flipped} inverted");
	}
}

fn config(window: &TestWindow, cursor: Cursor) -> Config {
	Config {
		source: window.source(),
		cursor,
		..Default::default()
	}
}

/// Holds the accessibility settings' pointer size, and restores it on drop. It is
/// never saved to the user's profile.
struct PointerSize {
	restore: f64,
}

impl PointerSize {
	fn hold(enlarged_by: f64) -> Self {
		let restore = enlarged();
		Self::set(enlarged_by);
		Self { restore }
	}

	fn set(enlarged_by: f64) {
		let size = (enlarged_by * 32.0) as usize;
		// SAFETY: the action takes the size itself in place of a pointer.
		unsafe {
			SystemParametersInfoW(
				SYSTEM_PARAMETERS_INFO_ACTION(0x2029),
				0,
				Some(size as *mut c_void),
				Default::default(),
			)
		}
		.expect("change the pointer size");
		assert_eq!(enlarged(), enlarged_by);
	}
}

impl Drop for PointerSize {
	fn drop(&mut self) {
		Self::set(self.restore);
	}
}

/// The reported pointer covers the pixels that a drawn one changes, at the
/// frame's own size and scaled down, and at an enlarged pointer size.
#[tokio::test]
#[ignore = "requires a Windows desktop; moves the mouse cursor over a test window"]
async fn wgc_cursor_is_reported_where_it_would_be_drawn() {
	let window = TestWindow::odd(641, 481);
	let _mouse = Mouse::present();
	window.hover().await;
	for (enlarged_by, width) in [(1.0, None), (1.0, Some(480)), (1.5, None), (1.5, Some(480))] {
		let _size = PointerSize::hold(enlarged_by);
		let open = async |cursor| -> (Stream, Frame) {
			let mut config = config(&window, cursor);
			config.width = width;
			config.height = width.map(|width| width * 3 / 4);
			let mut stream = capture::open(&config).await.expect("open WGC");
			let frame = next(&mut stream).await.unwrap().expect("first frame");
			(stream, frame)
		};
		let (stream, bare) = open(Cursor::Separate).await;
		let pointer = stream.cursor().unwrap().state().pointer.expect("a visible pointer");
		let (_, drawn) = open(Cursor::Drawn).await;
		assert_reported_where_drawn(&bare, &drawn, &pointer);
	}
}

#[tokio::test]
#[ignore = "requires a Windows desktop; moves the mouse cursor over a test window"]
async fn wgc_cursor_follows_the_pointer_and_leaves_with_it() {
	let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
	let _mouse = Mouse::present();
	window.hover().await;
	let mut stream = capture::open(&config(&window, Cursor::Separate))
		.await
		.expect("open WGC");
	next(&mut stream).await.unwrap().expect("first frame");
	let mut cursor = stream.cursor().unwrap();
	let first = cursor.next().await.unwrap().pointer.expect("a visible pointer");

	let desktop = {
		let _dpi = DpiContext::enter().unwrap();
		cursor_info().unwrap().ptScreenPos
	};
	let mut move_to = async |x: i32, y: i32| {
		{
			let _dpi = DpiContext::enter().unwrap();
			// SAFETY: moves the pointer of this session's desktop.
			unsafe { SetCursorPos(x, y) }.unwrap();
		}
		// Windows reports no input event for this move, so it must be sampled.
		kio::clock::timeout(std::time::Duration::from_secs(5), cursor.next())
			.await
			.expect("the move was missed")
			.expect("the capture is live")
			.pointer
	};
	let moved = move_to(desktop.x + 40, desktop.y - 25)
		.await
		.expect("still over the window");
	assert_eq!(moved.shape, first.shape);
	assert_eq!(moved.position.x, first.position.x + 40);
	assert_eq!(moved.position.y, first.position.y - 25);
	assert_eq!(move_to(5, 5).await, None);

	drop(stream);
	while cursor.next().await.is_some() {}

	// The frames hold the old picture while a resize settles, then end.
	window.hover().await;
	let mut stream = capture::open(&config(&window, Cursor::Separate))
		.await
		.expect("reopen WGC");
	next(&mut stream).await.unwrap().expect("first frame");
	let mut cursor = stream.cursor().unwrap();
	cursor.next().await.unwrap().pointer.expect("a visible pointer");
	window.resize(701, 521);
	while let Some(state) = cursor.next().await {
		assert_eq!(state.pointer, None);
	}
}

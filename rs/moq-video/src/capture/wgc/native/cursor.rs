//! Follows the pointer for a [`Cursor::Separate`](crate::capture::Cursor::Separate)
//! capture, since WGC draws the cursor or leaves it out but never describes it.
//!
//! The position is sampled: Windows raises an accessibility event for real mouse
//! input, but none when a program moves the pointer.

use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
	BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW,
	GetObjectW, HBITMAP, HDC, HMONITOR, MONITORINFO, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{
	CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, HCURSOR, HICON, ICONINFO, SYSTEM_PARAMETERS_INFO_ACTION,
	SystemParametersInfoW,
};

use super::super::icon;
use super::{DpiContext, display_index, error, hidden, monitors, window_handle};
use crate::capture::Source;
use crate::capture::cursor::{Area, Hotspot, Pointer, Shape, scale};
use crate::{Error, Size};

/// Return a function that samples the pointer over `source`, whose frames are
/// `frame` in size.
pub(super) fn follow(
	source: &Source,
	frame: Size,
) -> Result<impl FnMut() -> Result<Option<Pointer>, Error> + use<>, Error> {
	// Physical pixels, as WGC captures them. It covers this thread until dropped.
	let dpi = DpiContext::enter()?;
	let target = Target::find(source)?;
	// Fails later while a secure desktop is up. From the start, it will not do.
	cursor_info()?;
	let mut opened = None;
	let mut shown: Option<Shown> = None;
	Ok(move || {
		let _ = &dpi;
		// The secure desktop of a UAC prompt or a locked session has a pointer
		// that this process may not see.
		let Ok(info) = cursor_info() else {
			return Ok(None);
		};
		// A source that just closed has none. The frames report that.
		let Some(area) = target.area().filter(|_| info.flags == CURSOR_SHOWING) else {
			return Ok(None);
		};
		// While a resize settles, the frames hold the picture from before it, where
		// this pointer has no place. The capture then ends, to be reopened.
		let size = (area.width, area.height);
		if *opened.get_or_insert(size) != size {
			return Ok(None);
		}
		let point = info.ptScreenPos;
		let Some(position) = area.position(f64::from(point.x) + 0.5, f64::from(point.y) + 0.5, frame) else {
			return Ok(None);
		};
		let enlarged = enlarged();
		let zoom = (
			f64::from(frame.width) / area.width * enlarged,
			f64::from(frame.height) / area.height * enlarged,
		);
		if shown
			.as_ref()
			.is_none_or(|shown| (shown.cursor, shown.zoom) != (info.hCursor, zoom))
		{
			shown = Some(Shown {
				cursor: info.hCursor,
				zoom,
				shape: shape(info.hCursor, zoom)?,
			});
		}
		let shape = shown.as_ref().and_then(|shown| shown.shape.clone());
		Ok(shape.map(|shape| Pointer { shape, position }))
	})
}

/// The last cursor read, and how much larger than its image the frame shows it.
struct Shown {
	cursor: HCURSOR,
	zoom: (f64, f64),
	/// `None` for a cursor that shows nothing.
	shape: Option<Arc<Shape>>,
}

fn cursor_info() -> Result<CURSORINFO, Error> {
	let mut info = CURSORINFO {
		cbSize: size_of::<CURSORINFO>() as u32,
		..Default::default()
	};
	// SAFETY: `info` is writable and names its own size.
	unsafe { GetCursorInfo(&mut info) }.map_err(|e| error("read the cursor", e))?;
	Ok(info)
}

/// How much larger than its image Windows shows every cursor, for the pointer
/// size in its accessibility settings. The image already follows the display's
/// scaling.
fn enlarged() -> f64 {
	/// What Settings changes through 0x2029. The SDK names neither.
	const POINTER_SIZE: SYSTEM_PARAMETERS_INFO_ACTION = SYSTEM_PARAMETERS_INFO_ACTION(0x2028);
	/// The size that leaves cursors as they are.
	const DEFAULT: u32 = 32;
	let mut size = DEFAULT;
	// SAFETY: the action writes one integer, and `size` is one.
	let read = unsafe { SystemParametersInfoW(POINTER_SIZE, 0, Some((&raw mut size).cast()), Default::default()) };
	// Windows before 10 1903 has no such setting, and refuses to read it.
	if read.is_err() {
		return 1.0;
	}
	f64::from(size) / f64::from(DEFAULT)
}

/// What the capture shows, found as the capture itself found it.
enum Target {
	Monitor(HMONITOR),
	Window(HWND),
}

impl Target {
	fn find(source: &Source) -> Result<Self, Error> {
		match source {
			Source::Display(selection) => {
				let index = display_index(selection.id.as_deref())?;
				let monitor = monitors()?
					.into_iter()
					.nth(index)
					.ok_or_else(|| Error::SourceUnavailable(format!("no display at index {index}")))?;
				Ok(Self::Monitor(monitor.handle))
			}
			Source::Window(selector) => Ok(Self::Window(HWND(window_handle(selector)? as *mut c_void))),
			_ => Err(Error::Unsupported("WGC captures one display or window".into())),
		}
	}

	/// The desktop pixels that the frame shows, or `None` while it shows none.
	fn area(&self) -> Option<Area> {
		let rect = match *self {
			Self::Monitor(monitor) => {
				let mut info = MONITORINFO {
					cbSize: size_of::<MONITORINFO>() as u32,
					..Default::default()
				};
				// SAFETY: `info` is writable and names its own size. A monitor
				// that went away fails the call.
				unsafe { GetMonitorInfoW(monitor, &mut info) }
					.as_bool()
					.then_some(info.rcMonitor)
			}
			Self::Window(window) => {
				let mut rect = RECT::default();
				// SAFETY: the attribute is a RECT, and a window that went away
				// fails the call.
				let read = unsafe {
					DwmGetWindowAttribute(
						window,
						DWMWA_EXTENDED_FRAME_BOUNDS,
						(&raw mut rect).cast(),
						size_of::<RECT>() as u32,
					)
				};
				(read.is_ok() && !hidden(window)).then_some(rect)
			}
		}?;
		// An odd edge is cropped off the frame, not scaled into it.
		Some(Area {
			x: rect.left.into(),
			y: rect.top.into(),
			width: f64::from((rect.right - rect.left) & !1),
			height: f64::from((rect.bottom - rect.top) & !1),
		})
	}
}

/// Read a cursor's image as the frame would show it, or `None` when it shows
/// nothing.
fn shape(cursor: HCURSOR, zoom: (f64, f64)) -> Result<Option<Arc<Shape>>, Error> {
	let Some(Icon {
		size,
		pixels,
		hotspot: (x, y),
	}) = Icon::read(cursor)?
	else {
		return Ok(None);
	};
	let axis = |pixels: u32, zoom: f64| ((f64::from(pixels) * zoom).round() as u32).max(1);
	let shown = Size::new(axis(size.width, zoom.0), axis(size.height, zoom.1));
	Ok(Shape::visible(
		shown,
		scale(pixels, size, shown)?,
		// The pixel that covers the middle of the hotspot's.
		Hotspot {
			x: ((f64::from(x) + 0.5) * zoom.0) as i32,
			y: ((f64::from(y) + 0.5) * zoom.1) as i32,
		},
	))
}

/// A cursor's image at its own size, with straight alpha.
struct Icon {
	size: Size,
	pixels: Vec<u8>,
	hotspot: (u32, u32),
}

impl Icon {
	/// `None` when its application destroyed it first, which leaves the pointer
	/// without one.
	fn read(cursor: HCURSOR) -> Result<Option<Self>, Error> {
		let mut info = ICONINFO::default();
		// SAFETY: `info` is writable. The call fails on a stale handle.
		if unsafe { GetIconInfo(HICON(cursor.0), &mut info) }.is_err() {
			return Ok(None);
		}
		// Both bitmaps are copies that this owns.
		let (mask, color) = (Bitmap(info.hbmMask), Bitmap(info.hbmColor));
		let (mut size, mut mask) = mask.pixels()?;
		let color = if info.hbmColor.is_invalid() {
			// Monochrome: the bottom half of the mask is the color.
			size.height /= 2;
			mask.split_off(size.width as usize * size.height as usize)
		} else {
			color.pixels()?.1
		};
		if color.len() != mask.len() {
			return Err(Error::codec(anyhow::anyhow!("a cursor's bitmaps differ in size")));
		}
		Ok(Some(Self {
			size,
			pixels: icon::decode(size.width as usize, &color, &mask),
			hotspot: (info.xHotspot, info.yHotspot),
		}))
	}
}

/// Deletes a bitmap that [`GetIconInfo`] made.
struct Bitmap(HBITMAP);

impl Bitmap {
	/// Every pixel as BGRA, in rows from the top.
	fn pixels(&self) -> Result<(Size, Vec<[u8; 4]>), Error> {
		let failed = |what| error(what, windows::core::Error::from_thread());
		let mut bitmap = BITMAP::default();
		// SAFETY: `bitmap` is writable and holds the size passed.
		let read = unsafe {
			GetObjectW(
				self.0.into(),
				size_of::<BITMAP>() as i32,
				Some((&raw mut bitmap).cast()),
			)
		};
		let (Ok(width), Ok(height)) = (u32::try_from(bitmap.bmWidth), u32::try_from(bitmap.bmHeight)) else {
			return Err(failed("measure the cursor"));
		};
		if read == 0 || width == 0 || height == 0 {
			return Err(failed("measure the cursor"));
		}
		let mut info = BITMAPINFO {
			bmiHeader: BITMAPINFOHEADER {
				biSize: size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: bitmap.bmWidth,
				// Negative counts rows from the top.
				biHeight: -bitmap.bmHeight,
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB.0,
				..Default::default()
			},
			..Default::default()
		};
		let mut pixels = vec![[0; 4]; width as usize * height as usize];
		let screen = Screen::open()?;
		// SAFETY: `info` asks for `height` rows of `width` 32-bit pixels, which is
		// what `pixels` holds.
		let rows = unsafe {
			GetDIBits(
				screen.0,
				self.0,
				0,
				height,
				Some(pixels.as_mut_ptr().cast()),
				&mut info,
				DIB_RGB_COLORS,
			)
		};
		if rows.unsigned_abs() != height {
			return Err(failed("read the cursor's pixels"));
		}
		Ok((Size::new(width, height), pixels))
	}
}

impl Drop for Bitmap {
	fn drop(&mut self) {
		if !self.0.is_invalid() {
			// SAFETY: this owns the bitmap, and no device context has it selected.
			let _ = unsafe { DeleteObject(self.0.into()) };
		}
	}
}

/// The screen's device context, which [`GetDIBits`] converts colors through.
struct Screen(HDC);

impl Screen {
	fn open() -> Result<Self, Error> {
		// SAFETY: no window asks for the whole screen, and `Drop` releases it.
		let screen = unsafe { GetDC(None) };
		if screen.is_invalid() {
			return Err(error("open the screen", windows::core::Error::from_thread()));
		}
		Ok(Self(screen))
	}
}

impl Drop for Screen {
	fn drop(&mut self) {
		// SAFETY: `GetDC` returned this for no window, on this thread.
		unsafe { ReleaseDC(None, self.0) };
	}
}

#[cfg(test)]
mod test;

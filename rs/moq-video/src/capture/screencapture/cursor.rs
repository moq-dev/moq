//! Follows the pointer for a [`Cursor::Separate`](crate::capture::Cursor::Separate)
//! capture, since ScreenCaptureKit draws the cursor or leaves it out but never
//! describes it.
//!
//! All of it is sampled: macOS announces no change to another application's
//! cursor. None of it needs a permission beyond the capture's own.

use std::sync::{Arc, Mutex};

use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGColorSpace, CGContext, CGDirectDisplayID, CGDisplayBounds, CGEvent, CGImageAlphaInfo,
	CGWindowID, CGWindowListCopyWindowInfo, CGWindowListOption, kCGColorSpaceSRGB, kCGWindowBounds,
	kCGWindowIsOnscreen,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::rect;
use crate::capture::cursor::{Hotspot, Pointer, Position, Shape, unpremultiply};
use crate::{Error, Size};

/// Return a function that samples the pointer over `target`. `layout` is where
/// the last of its frames, `frame` in size, showed it.
pub(super) fn follow(
	target: Target,
	layout: Arc<Mutex<Option<Layout>>>,
	frame: Size,
) -> Result<impl FnMut() -> Result<Option<Pointer>, Error> + use<>, Error> {
	// Apple documents that a future macOS will always return nothing here.
	autoreleasepool(|_| system_cursor().is_some())
		.then_some(())
		.ok_or_else(|| Error::Unsupported("this macOS does not report the cursor of other applications".into()))?;
	let current = move || *layout.lock().unwrap();
	current()
		.ok_or_else(|| Error::Unsupported("ScreenCaptureKit does not say where its frames show the source".into()))?;

	Ok(move || {
		autoreleasepool(|_| {
			// A source that just closed has no origin. The frames report that.
			let (Some(layout), Some(origin), true) = (current(), target.origin(), visible()) else {
				return Ok(None);
			};
			let Some(position) = layout.position(origin, location()?, frame) else {
				return Ok(None);
			};
			let Some(cursor) = system_cursor() else {
				return Ok(None);
			};
			let shape = shape(&cursor, layout.zoom)?;
			Ok(shape.map(|shape| Pointer { shape, position }))
		})
	})
}

/// What a capture shows, as CoreGraphics names it.
#[derive(Clone, Copy, Debug)]
pub(super) enum Target {
	Display(CGDirectDisplayID),
	Window(CGWindowID),
}

impl Target {
	/// Its top-left corner in global points, or `None` while it is not on screen.
	fn origin(self) -> Option<CGPoint> {
		let bounds = match self {
			Self::Display(display) => CGDisplayBounds(display),
			Self::Window(window) => {
				let windows = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, window)?;
				// SAFETY: CFArray, CFDictionary, and CFString are toll-free bridged to
				// their Foundation counterparts, the call documents an array of
				// dictionaries keyed by strings, and the retained array outlives these
				// borrows.
				let (windows, bounds, onscreen) = unsafe {
					(
						&*CFRetained::as_ptr(&windows)
							.as_ptr()
							.cast::<NSArray<NSDictionary<NSString>>>(),
						&*(&raw const *kCGWindowBounds).cast::<NSString>(),
						&*(&raw const *kCGWindowIsOnscreen).cast::<NSString>(),
					)
				};
				let info = windows.firstObject()?;
				// The key is left out of a window that is off screen.
				let onscreen = info.objectForKey(onscreen)?.downcast::<NSNumber>().ok()?;
				onscreen
					.boolValue()
					.then(|| rect(&*info.objectForKey(bounds)?.downcast::<NSDictionary>().ok()?))??
			}
		};
		(bounds.size.width > 0.0 && bounds.size.height > 0.0).then_some(bounds.origin)
	}
}

/// Where a frame shows its source.
#[derive(Clone, Copy, Debug)]
pub(super) struct Layout {
	/// In frame pixels.
	content: CGRect,
	/// Frame pixels per point of the source.
	zoom: f64,
}

impl Layout {
	/// `content` is in the frame's points, `scale` of them per point of the
	/// source and `pixels` per frame point, as ScreenCaptureKit attaches them.
	pub fn new(content: CGRect, scale: f64, pixels: f64) -> Option<Self> {
		let zoom = scale * pixels;
		(zoom.is_finite() && zoom > 0.0).then(|| Self {
			content: CGRect::new(
				CGPoint::new(content.origin.x * pixels, content.origin.y * pixels),
				CGSize::new(content.size.width * pixels, content.size.height * pixels),
			),
			zoom,
		})
	}

	/// The pixel of a `frame` showing `pointer`, or `None` outside the source,
	/// whose top-left corner is `origin`.
	fn position(self, origin: CGPoint, pointer: CGPoint, frame: Size) -> Option<Position> {
		let axis = |pointer: f64, origin: f64, start: f64, length: f64| {
			let offset = (pointer - origin) * self.zoom;
			(0.0..length).contains(&offset).then(|| (start + offset).floor() as i64)
		};
		let Self { content, .. } = self;
		Position::within(
			axis(pointer.x, origin.x, content.origin.x, content.size.width)?,
			axis(pointer.y, origin.y, content.origin.y, content.size.height)?,
			frame,
		)
	}
}

/// Where the pointer is, in global points from the main display's top-left corner.
fn location() -> Result<CGPoint, Error> {
	let event = CGEvent::new(None).ok_or_else(|| Error::codec(anyhow::anyhow!("macOS did not locate the pointer")))?;
	Ok(CGEvent::location(Some(&event)))
}

/// Whether any cursor shows, whichever application hid it.
fn visible() -> bool {
	#[expect(deprecated, reason = "macOS has no other way to tell, and still answers this one")]
	objc2_core_graphics::CGCursorIsVisible()
}

/// The cursor on screen, whichever application set it.
fn system_cursor() -> Option<Retained<NSCursor>> {
	#[expect(
		deprecated,
		reason = "ScreenCaptureKit, its replacement, only draws the cursor into the frame"
	)]
	NSCursor::currentSystemCursor()
}

/// Draw `cursor` at `zoom` pixels per point, or `None` when nothing of it shows.
fn shape(cursor: &NSCursor, zoom: f64) -> Result<Option<Arc<Shape>>, Error> {
	let image = cursor.image();
	let points = image.size();
	let pixels = |points: f64| (points * zoom).round().max(1.0) as u32;
	let size = Size::new(pixels(points.width), pixels(points.height));
	let area = CGRect::new(
		CGPoint::ZERO,
		CGSize::new(f64::from(size.width), f64::from(size.height)),
	);

	// Asking for this many pixels picks the closest of the image's resolutions.
	let mut proposed = area;
	// SAFETY: the rectangle is writable, and there are no hints to mistype.
	let Some(picture) = (unsafe { image.CGImageForProposedRect_context_hints(&mut proposed, None, None) }) else {
		return Ok(None);
	};

	let (width, height) = (size.width as usize, size.height as usize);
	let mut rgba = vec![0; width * height * 4];
	// SAFETY: the name is a constant that CoreGraphics exports.
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
	// SAFETY: `rgba` holds `height` rows of `width` four-byte pixels, and
	// outlives the context, which is dropped before anything else touches it.
	let context = unsafe {
		CGBitmapContextCreate(
			rgba.as_mut_ptr().cast(),
			width,
			height,
			8,
			width * 4,
			space.as_deref(),
			CGImageAlphaInfo::PremultipliedLast.0,
		)
	}
	.ok_or_else(|| Error::codec(anyhow::anyhow!("no {size:?} bitmap to draw the cursor into")))?;
	CGContext::draw_image(Some(&context), area, Some(&picture));
	drop(context);
	unpremultiply(&mut rgba);

	let hotspot = cursor.hotSpot();
	let hotspot = Hotspot {
		x: (hotspot.x * zoom).floor() as i32,
		y: (hotspot.y * zoom).floor() as i32,
	};
	Ok(Shape::visible(size, rgba, hotspot))
}

#[cfg(test)]
mod test;

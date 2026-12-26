//! Follows the pointer for a [`Cursor::Separate`](crate::capture::Cursor::Separate)
//! capture, on a connection of its own so a slow frame never holds it up.
//!
//! XFixes announces each new shape. Nothing announces every move: XInput2's raw
//! motion events miss a pointer another client warps, so the position is queried.

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{self, ConnectionExt as _, CursorNotifyMask, GetCursorImageReply};
use x11rb::protocol::xproto::{ConnectionExt as _, MapState, Window};
use x11rb::rust_connection::RustConnection;

use super::{connect, monitors, source};
use crate::capture::cursor::{Hotspot, Pointer, Position, Shape, unpremultiply};
use crate::{Error, Size};

use std::sync::Arc;

/// The extension XWayland identifies itself with since 23.1. Before that it
/// names every output `XWAYLAND0` and so on.
const XWAYLAND: &str = "XWAYLAND";

/// The pixels a capture copies: `size` of them from `x`, `y` in `window`, which
/// is the root for a display.
#[derive(Clone, Copy)]
pub(super) struct Region {
	pub window: Window,
	pub x: i16,
	pub y: i16,
	pub size: Size,
}

/// Subscribe to shape changes and return a function that samples the pointer.
pub(super) fn follow(region: Region) -> Result<impl FnMut() -> Result<Option<Pointer>, Error>, Error> {
	let (connection, screen) = connect()?;
	let root = connection.setup().roots[screen].root;
	if connection.extension_information(XWAYLAND).map_err(source)?.is_some()
		|| monitors(&connection, root)?
			.iter()
			.any(|monitor| monitor.name.starts_with(XWAYLAND))
	{
		return Err(Error::Unsupported(
			"reporting the cursor through XWayland, which only sees it over its own windows; capture from the system picker instead"
				.to_string(),
		));
	}
	if connection
		.extension_information(xfixes::X11_EXTENSION_NAME)
		.map_err(source)?
		.is_none()
	{
		return Err(Error::Unsupported(
			"reporting the cursor on an X11 server without XFixes, which has its shape".to_string(),
		));
	}
	connection
		.xfixes_query_version(5, 0)
		.map_err(source)?
		.reply()
		.map_err(source)?;
	connection
		.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)
		.map_err(source)?
		.check()
		.map_err(source)?;
	let mut follower = Follower {
		connection,
		region,
		shape: None,
		changed: true,
	};
	Ok(move || follower.sample())
}

struct Follower {
	connection: RustConnection,
	region: Region,
	/// `None` while the current shape shows nothing.
	shape: Option<Arc<Shape>>,
	/// Whether the shape changed since it was last read.
	changed: bool,
}

impl Follower {
	fn sample(&mut self) -> Result<Option<Pointer>, Error> {
		// Its replies queue every event before them, so the shape read below is
		// current.
		let position = self.position()?;
		while let Some(event) = self.connection.poll_for_event().map_err(source)? {
			self.changed |= matches!(event, Event::XfixesCursorNotify(_));
		}
		let Some(position) = position else {
			return Ok(None);
		};
		if self.changed {
			let image = self
				.connection
				.xfixes_get_cursor_image()
				.map_err(source)?
				.reply()
				.map_err(source)?;
			self.shape = shape(&image);
			self.changed = false;
		}
		Ok(self.shape.clone().map(|shape| Pointer { shape, position }))
	}

	/// Where the pointer is in the frame, or `None` outside it or while the
	/// window is unmapped.
	fn position(&self) -> Result<Option<Position>, Error> {
		// Both go out before either reply is awaited, for one round trip.
		let pointer = self.connection.query_pointer(self.region.window).map_err(source)?;
		let attributes = self
			.connection
			.get_window_attributes(self.region.window)
			.map_err(source)?;
		let pointer = pointer.reply().map_err(source)?;
		let attributes = attributes.reply().map_err(source)?;
		if !pointer.same_screen || attributes.map_state != MapState::VIEWABLE {
			return Ok(None);
		}
		Ok(Position::within(
			i64::from(pointer.win_x) - i64::from(self.region.x),
			i64::from(pointer.win_y) - i64::from(self.region.y),
			self.region.size,
		))
	}
}

/// XFixes packs premultiplied ARGB into native-endian words.
fn shape(image: &GetCursorImageReply) -> Option<Arc<Shape>> {
	let mut pixels: Vec<u8> = image
		.cursor_image
		.iter()
		.flat_map(|pixel| {
			let [alpha, red, green, blue] = pixel.to_be_bytes();
			[red, green, blue, alpha]
		})
		.collect();
	unpremultiply(&mut pixels);
	Shape::visible(
		Size::new(image.width.into(), image.height.into()),
		pixels,
		Hotspot {
			x: image.xhot.into(),
			y: image.yhot.into(),
		},
	)
}

#[cfg(test)]
mod test;

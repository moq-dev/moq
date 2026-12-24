//! The mouse cursor of a [`Cursor::Separate`](super::Cursor::Separate) capture,
//! reported beside its frames so a viewer can draw the pointer itself.
//!
//! [`Stream::cursor`](super::Stream::cursor) returns a [`Consumer`], which reads
//! the current [`State`] and waits for the next. Each state carries the whole
//! [`Shape`], so a reader that joins late never waits for one. To publish the
//! report, send a shape's image once and name it by [`Shape::id`] afterwards.

use std::fmt;
use std::sync::Arc;
use std::task::{Poll, ready};

use moq_net::Timestamp;

use crate::convert::Rgba;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
mod producer;
#[cfg(target_os = "windows")]
pub(super) use producer::Area;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
pub(super) use producer::Producer;
#[cfg(target_os = "windows")]
pub(super) use producer::scale;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use producer::unpremultiply;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
mod sampler;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
pub(super) use sampler::Sampler;

/// Where the pointer was, and what it looked like, from `timestamp` on.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct State {
	/// When the pointer last changed, on the timeline of the capture's frames.
	pub timestamp: Timestamp,
	/// The pointer, or `None` while it is hidden or outside the captured area.
	pub pointer: Option<Pointer>,
}

/// A visible pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pointer {
	/// What it looks like.
	pub shape: Arc<Shape>,
	/// The frame pixel it points at, where the shape's hotspot goes.
	pub position: Position,
}

/// A pixel, counted right and down from the top-left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Position {
	/// Pixels from the left edge.
	pub x: u32,
	/// Pixels from the top edge.
	pub y: u32,
}

/// A pixel of a cursor image, counted right and down from its top-left corner.
///
/// It may lie outside the image, and is negative when the image starts to the
/// right of or below the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotspot {
	/// Pixels from the left edge.
	pub x: i32,
	/// Pixels from the top edge.
	pub y: i32,
}

/// A cursor image and the pixel of it that points.
///
/// One image pixel covers one frame pixel, so drawing the image with its
/// hotspot at [`Pointer::position`] shows what
/// [`Cursor::Drawn`](super::Cursor::Drawn) would have.
#[derive(Clone)]
pub struct Shape {
	id: u64,
	image: Rgba,
	hotspot: Hotspot,
}

impl Shape {
	/// Names this image and hotspot: equal shapes share an id, across reopened
	/// captures too. It is only stable within one process.
	pub fn id(&self) -> u64 {
		self.id
	}

	/// The pixels, with straight (not premultiplied) alpha.
	pub fn image(&self) -> &Rgba {
		&self.image
	}

	/// The pixel of the image that sits at [`Pointer::position`].
	pub fn hotspot(&self) -> Hotspot {
		self.hotspot
	}
}

/// Prints the id, size, and hotspot, never the pixels.
impl fmt::Debug for Shape {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Shape")
			.field("id", &self.id)
			.field("size", &self.image.size())
			.field("hotspot", &self.hotspot)
			.finish_non_exhaustive()
	}
}

/// Shapes are equal when their ids are.
impl PartialEq for Shape {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}
impl Eq for Shape {}

/// The state readers share, counted so a reader can tell it has seen it.
struct Report {
	state: State,
	revision: u64,
}

/// Reads the pointer of a [`Cursor::Separate`](super::Cursor::Separate) capture,
/// without keeping the capture open.
///
/// This is the current state, not an event log: a reader that falls behind skips
/// to the newest one.
#[derive(Clone)]
pub struct Consumer {
	report: kio::Consumer<Report>,
	/// The last revision [`poll_next`](Self::poll_next) returned.
	seen: Option<u64>,
}

impl Consumer {
	/// Return the current state without waiting.
	pub fn state(&self) -> State {
		self.report.read().state.clone()
	}

	/// Return the current state the first time, then each newer one, and `None`
	/// once the capture ends. [`Stream::read`](super::Stream::read) says why it
	/// ended.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<State>> {
		let seen = self.seen;
		let result = ready!(self.report.poll(waiter, |report| match Some(report.revision) != seen {
			true => Poll::Ready((report.revision, report.state.clone())),
			false => Poll::Pending,
		}));
		let Ok((revision, state)) = result else {
			return Poll::Ready(None);
		};
		self.seen = Some(revision);
		Poll::Ready(Some(state))
	}
}

impl fmt::Debug for Consumer {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Consumer").field("state", &self.state()).finish()
	}
}

#[cfg(test)]
pub(super) mod test;

//! Decoded video on its way to a screen.

mod decode;
mod frames;

pub(crate) use decode::{Control, Decoder, Picture, PictureKind, Run, Video};

/// The decoder waits on both queue space and changes to the presentation schedule.
#[derive(Default)]
pub(crate) struct VideoQueue {
	pub(crate) pictures: std::collections::VecDeque<Picture>,
	wake: u64,
}

impl VideoQueue {
	pub(crate) fn wake(&mut self) {
		self.wake = self.wake.wrapping_add(1);
	}
}
pub use frames::{Frames, Wake};

/// The viewer's preferences for video rendition selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Target {
	/// Prefer this viewport orientation. A square or absent viewport has no preference.
	pub orientation: Option<hang::catalog::Orientation>,
}

impl Target {
	/// Target a viewport with the given orientation.
	pub fn new(orientation: Option<hang::catalog::Orientation>) -> Self {
		Self { orientation }
	}
}

//! Decoded video on its way to a screen.

mod decode;
mod frames;

pub(crate) use decode::{Decoder, Picture, Video};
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

//! A smaller simulcast rendition scaled from a source's frames.

use crate::{Color, Error, Size};

use super::encoder::Config;

/// A smaller rendition scaled from a source's frames, published as `video/<name>`.
///
/// Its bitrate is the default for its size, frame rate, and codec, which must come out below
/// the next larger rendition's: a capture fails once it learns the source's size otherwise.
/// Chain its [`Producer`](super::Producer) below the next larger one with
/// [`Options::lower`](super::Options::lower).
#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
	name: String,
	scale: f64,
}

impl Rendition {
	/// A rendition named `name` holding `scale` of the source's pixels, such as 0.25 for half
	/// the width and half the height.
	///
	/// Refuses a scale outside (0, 1), and a name that is empty or holds a `/`.
	pub fn new(name: impl Into<String>, scale: f64) -> Result<Self, Error> {
		let name = name.into();
		if name.is_empty() || name.contains('/') {
			return Err(Error::UnsupportedConfig(format!(
				"rendition name `{name}` must be non-empty without a `/`"
			)));
		}
		// Written so NaN fails too.
		if !(scale > 0.0 && scale < 1.0) {
			return Err(Error::UnsupportedConfig(format!(
				"rendition `{name}` scale {scale} is not between 0 and 1"
			)));
		}
		Ok(Self { name, scale })
	}

	/// The name, which publishes as `video/<name>`.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The fraction of the source's pixels it holds.
	pub fn scale(&self) -> f64 {
		self.scale
	}

	/// The track it publishes on.
	pub fn track(&self) -> String {
		format!("video/{}", self.name)
	}

	/// The encoder for this rendition of a source `source` encodes: scaled on the encoder's
	/// own thread or device, at the default bitrate for its size, in the source's color space.
	pub fn config(&self, source: &Config) -> Result<Config, Error> {
		let size = self.size(source.size())?;
		let mut config = source.clone();
		config.width = size.width;
		config.height = size.height;
		// Derived from the scaled size: the source's bitrate is its own rendition's.
		config.bitrate = None;
		config.resize = Some(crate::resize::Config::default());
		// A scaled frame keeps its source's space, which the scaled size could infer otherwise.
		config.color = Some(source.color.unwrap_or_else(|| Color::infer(source.size())));
		Ok(config)
	}

	/// Its size for a `source` frame: each side scaled by the square root, rounded down to even
	/// for 4:2:0 chroma.
	fn size(&self, source: Size) -> Result<Size, Error> {
		let ratio = self.scale.sqrt();
		// Truncating is the rounding down; the product never exceeds the source side.
		let side = |pixels: u32| (f64::from(pixels) * ratio) as u32 & !1;
		let size = Size::new(side(source.width), side(source.height));
		if size.width == 0 || size.height == 0 {
			return Err(Error::UnsupportedConfig(format!(
				"rendition `{}` scales a {source} source to nothing",
				self.name
			)));
		}
		Ok(size)
	}
}

/// Parses `name=scale`, as the `moq` CLI's `--rendition` takes it.
impl std::str::FromStr for Rendition {
	type Err = Error;

	fn from_str(arg: &str) -> Result<Self, Error> {
		let (name, scale) = arg
			.split_once('=')
			.ok_or_else(|| Error::UnsupportedConfig(format!("expected NAME=SCALE, got `{arg}`")))?;
		let scale = scale
			.parse()
			.map_err(|err| Error::UnsupportedConfig(format!("invalid rendition scale `{scale}`: {err}")))?;
		Self::new(name, scale)
	}
}

#[cfg(test)]
mod test;

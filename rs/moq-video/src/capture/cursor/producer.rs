//! What a backend needs to report its pointer.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use moq_net::Timestamp;

use super::{Consumer, Hotspot, Pointer, Position, Report, Shape, State};
#[cfg(any(target_os = "linux", target_os = "windows", test))]
use crate::Error;
use crate::Size;
use crate::convert::Rgba;

/// Writes one capture's report, which ends when this drops.
pub(crate) struct Producer {
	report: kio::Producer<Report>,
}

impl Producer {
	pub fn new(timestamp: Timestamp, pointer: Option<Pointer>) -> Self {
		Self {
			report: kio::Producer::new(Report {
				state: State { timestamp, pointer },
				revision: 0,
			}),
		}
	}

	/// Report the pointer as of `timestamp`, waking readers only on a change.
	pub fn update(&self, timestamp: Timestamp, pointer: Option<Pointer>) {
		if self.report.read().state.pointer == pointer {
			return;
		}
		// Nothing closes the channel but dropping this, its only producer.
		let Ok(mut report) = self.report.write() else { return };
		report.state = State { timestamp, pointer };
		report.revision += 1;
	}

	pub fn consume(&self) -> Consumer {
		Consumer {
			report: self.report.consume(),
			seen: None,
		}
	}
}

impl Shape {
	/// Wrap `size` straight-alpha RGBA pixels, or `None` when none of them show.
	pub(crate) fn visible(size: Size, pixels: Vec<u8>, hotspot: Hotspot) -> Option<Arc<Self>> {
		if pixels.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
			return None;
		}
		let mut hasher = DefaultHasher::new();
		(size.width, size.height, hotspot, &pixels).hash(&mut hasher);
		Some(Arc::new(Self {
			id: hasher.finish(),
			image: Rgba::new(size, pixels),
			hotspot,
		}))
	}
}

impl Position {
	/// The pixel at `x`, `y` of a `frame`-sized picture, or `None` outside it.
	pub(crate) fn within(x: i64, y: i64, frame: Size) -> Option<Self> {
		let axis = |value: i64, limit: u32| u32::try_from(value).ok().filter(|value| *value < limit);
		Some(Self {
			x: axis(x, frame.width)?,
			y: axis(y, frame.height)?,
		})
	}
}

/// The captured part of a desktop, in whatever units the system locates the pointer.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Area {
	pub x: f64,
	pub y: f64,
	pub width: f64,
	pub height: f64,
}

#[cfg(any(target_os = "windows", test))]
impl Area {
	/// The pixel showing a desktop point when `frame` pixels show this area, or
	/// `None` outside it.
	pub fn position(self, x: f64, y: f64, frame: Size) -> Option<Position> {
		let axis = |value: f64, start: f64, length: f64, pixels: u32| {
			// An empty area holds no point. The cast saturates, and `within` bounds it.
			(length > 0.0).then(|| ((value - start) * f64::from(pixels) / length).floor() as i64)
		};
		Position::within(
			axis(x, self.x, self.width, frame.width)?,
			axis(y, self.y, self.height, frame.height)?,
			frame,
		)
	}
}

/// Turn premultiplied alpha into straight alpha. The channel order is free, as
/// long as alpha is last.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn unpremultiply(pixels: &mut [u8]) {
	for pixel in pixels.as_chunks_mut::<4>().0 {
		let alpha = u16::from(pixel[3]);
		for channel in &mut pixel[..3] {
			*channel = match alpha {
				0 => 0,
				_ => ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8,
			};
		}
	}
}

/// Resample straight-alpha RGBA to the size the frame under it was scaled by.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn scale(pixels: Vec<u8>, from: Size, to: Size) -> Result<Vec<u8>, Error> {
	use fast_image_resize::images::{Image, ImageRef};
	use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

	if from == to {
		return Ok(pixels);
	}
	let failed = |error: &dyn std::fmt::Display| Error::codec(anyhow::anyhow!("scale the cursor: {error}"));
	let source = ImageRef::new(from.width, from.height, &pixels, PixelType::U8x4).map_err(|e| failed(&e))?;
	let mut scaled = Image::new(to.width, to.height, PixelType::U8x4);
	// Weights each pixel by its alpha, so a transparent one lends no color.
	let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
	Resizer::new()
		.resize(&source, &mut scaled, &options)
		.map_err(|e| failed(&e))?;
	Ok(scaled.into_vec())
}

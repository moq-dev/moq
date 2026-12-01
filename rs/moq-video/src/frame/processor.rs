//! D3D11 processor configuration, testable without a GPU or Windows host.

use crate::color::{Matrix, Range};
use crate::{Color, Error, Size};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Plan {
	pub source: Size,
	pub picture: Size,
	pub target: Size,
	pub bgra: bool,
	pub space: u32,
}

impl Plan {
	/// Scales NV12 from `source` to `target`, keeping `color`.
	///
	/// Refuses a resize that changes one axis and keeps the other. An NVIDIA RTX
	/// 500 (driver 32.0.15.9713) corrupts those: 1920x1080 to 640x1080 doubles
	/// the first luma row, and 1920x1080 to 1920x360 gets the whole picture
	/// wrong, while any change to both axes, even by 2 pixels, comes out right.
	/// The caller scales such a picture some other way.
	pub fn resize(source: Size, target: Size, color: Option<Color>) -> Result<Self, Error> {
		if (source.width == target.width) != (source.height == target.height) {
			return Err(Error::Unsupported(format!(
				"D3D11 cannot scale NV12 along one axis only, {source:?} to {target:?}"
			)));
		}
		Ok(Self {
			source,
			picture: source,
			target,
			bgra: false,
			space: color.map(space).transpose()?.unwrap_or(0),
		})
	}

	#[cfg(any(feature = "capture", all(target_os = "windows", feature = "render"), test))]
	pub fn capture(source: Size) -> Result<Self, Error> {
		let target = Size::new(source.width & !1, source.height & !1);
		if target.width == 0 || target.height == 0 || source.width > i32::MAX as u32 || source.height > i32::MAX as u32
		{
			return Err(Error::SourceUnavailable("screen has no capturable area".into()));
		}
		Ok(Self {
			source,
			picture: target,
			target,
			bgra: true,
			space: space(Color::infer(target))?,
		})
	}

	pub fn input_space(self) -> u32 {
		if self.bgra { RGB_FULL } else { self.space }
	}
}

// D3D11_VIDEO_PROCESSOR_COLOR_SPACE: RGB_Range is bit 1 (0 = full),
// YCbCr_Matrix bit 2 (1 = 709), Nominal_Range bits 4..6 (1 = limited, 2 = full).
const RGB_FULL: u32 = 2 << 4;

/// The D3D11 color space of `color`, which names only the BT.601 and BT.709
/// matrices.
fn space(color: Color) -> Result<u32, Error> {
	let matrix = match color.matrix {
		Matrix::Bt601 => 0,
		Matrix::Bt709 => 1,
		Matrix::Bt2020 => return Err(Error::Unsupported(format!("D3D11 cannot process {color:?}"))),
	};
	let range = match color.range {
		Range::Limited => 1,
		Range::Full => 2,
	};
	Ok((matrix << 2) | (range << 4))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn odd_capture_crops_instead_of_scaling() {
		let plan = Plan::capture(Size::new(801, 601)).unwrap();
		assert_eq!(plan.source, Size::new(801, 601));
		assert_eq!(plan.picture, Size::new(800, 600));
		assert_eq!(plan.picture, plan.target);
	}

	#[test]
	fn capture_refuses_empty_or_unrepresentable_rectangles() {
		for size in [Size::new(0, 600), Size::new(800, 1), Size::new(u32::MAX, 600)] {
			assert!(Plan::capture(size).is_err());
		}
	}

	#[test]
	fn capture_converts_full_rgb_to_the_declared_matrix_and_range() {
		for (height, matrix) in [(480, 0), (576, 0), (578, 1), (1080, 1)] {
			let plan = Plan::capture(Size::new(1920, height)).unwrap();
			assert_eq!(plan.input_space(), 2 << 4);
			assert_eq!(plan.space, (matrix << 2) | (1 << 4));
		}
	}

	#[test]
	fn resizing_preserves_color_across_the_sd_boundary() {
		for color in [Color::BT601, Color::BT709] {
			for color in [color, color.with_range(Range::Full)] {
				let plan = Plan::resize(Size::new(1920, 1080), Size::new(640, 360), Some(color)).unwrap();
				assert_eq!(plan.input_space(), space(color).unwrap());
				assert_eq!(plan.space, space(color).unwrap());
			}
		}
		assert_eq!(
			Plan::resize(Size::new(640, 480), Size::new(320, 240), None)
				.unwrap()
				.space,
			0
		);
		let hdr = Color {
			matrix: Matrix::Bt2020,
			..Color::BT709
		};
		assert!(Plan::resize(Size::new(640, 480), Size::new(320, 240), Some(hdr)).is_err());
	}

	#[test]
	fn resizing_refuses_a_single_axis() {
		let source = Size::new(1920, 1080);
		for target in [Size::new(640, 1080), Size::new(1920, 360)] {
			assert!(Plan::resize(source, target, Some(Color::BT709)).is_err());
		}
		// Both axes, even by 2 pixels, or neither.
		for target in [Size::new(640, 360), Size::new(1918, 1078), source] {
			assert!(Plan::resize(source, target, Some(Color::BT709)).is_ok());
		}
	}

	#[test]
	fn the_cache_distinguishes_conversion_resize_and_color() {
		let size = Size::new(1280, 720);
		let capture = Plan::capture(size).unwrap();
		let resize = Plan::resize(size, size, Some(Color::BT709)).unwrap();
		let full = Plan::resize(size, size, Some(Color::BT709.with_range(Range::Full))).unwrap();
		let unknown = Plan::resize(size, size, None).unwrap();
		let keys = std::collections::HashSet::from([capture, resize, full, unknown]);
		assert_eq!(keys.len(), 4);
	}
}

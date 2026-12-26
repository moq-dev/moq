//! The YUV -> RGB conversion the shader applies, as the shader's uniform.

use crate::Color;
use crate::color::Range;

/// The YUV to RGB conversion for one color space, as a shader uniform.
///
/// [`WGSL`](Self::WGSL) declares the matching struct and the function that
/// applies it, so a shader sampling an [`Imported`](super::Imported) frame's
/// planes converts exactly as [`Renderer`](super::Renderer) does. The default is
/// the identity, for a [`Layout::Rgba`](super::Layout::Rgba) frame that needs
/// something bound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conversion {
	/// A column-major 3x3 matrix padded to WGSL's 16-byte column stride, then
	/// the offsets to subtract from (Y, U, V) before the multiply.
	uniform: [f32; 16],
}

impl Default for Conversion {
	fn default() -> Self {
		#[rustfmt::skip]
		let uniform = [
			1.0, 0.0, 0.0, 0.0,
			0.0, 1.0, 0.0, 0.0,
			0.0, 0.0, 1.0, 0.0,
			0.0, 0.0, 0.0, 0.0,
		];
		Self { uniform }
	}
}

impl Conversion {
	/// WGSL declaring `struct MoqConversion` and
	/// `fn moq_yuv_to_rgb(yuv: vec3<f32>, conversion: MoqConversion) -> vec3<f32>`,
	/// to prepend to a shader of your own.
	///
	/// The function takes normalized samples as the plane textures return them
	/// and gives gamma-encoded RGB clamped to `0..=1`.
	pub const WGSL: &'static str = include_str!("color.wgsl");

	/// The conversion from `color` to full-range RGB.
	pub fn new(color: Color) -> Self {
		Self {
			uniform: uniform(color),
		}
	}

	/// The bytes of a WGSL `MoqConversion`, to write into a uniform or storage
	/// buffer at an offset aligned to 16.
	pub fn to_bytes(self) -> [u8; 64] {
		bytemuck::cast(self.uniform)
	}
}

/// The matrix and offsets of a [`Conversion`].
///
/// Deriving the matrix from `kr`/`kb` rather than pasting the usual table of
/// magic constants means a new color space is two numbers, and the limited
/// range scaling stays in one place.
fn uniform(color: Color) -> [f32; 16] {
	let (kr, kb) = color.matrix.weights();
	let kg = 1.0 - kr - kb;
	// The inverse of the RGB -> YCbCr matrix, which is fully determined by
	// kr/kb: Cb and Cr are the blue/red difference scaled into +-0.5.
	let (mut y, mut cb, mut cr) = (1.0f32, 2.0 * (1.0 - kb), 2.0 * (1.0 - kr));
	let (mut cb_g, mut cr_g) = (-cb * kb / kg, -cr * kr / kg);

	// Limited range: luma spans 219 of 255 codes starting at 16, chroma 224
	// centered on 128. Stretch both back to 0..1 so the matrix output is
	// full-range RGB.
	let y_offset = match color.range {
		Range::Limited => {
			let (luma, chroma) = (255.0 / 219.0, 255.0 / 224.0);
			y *= luma;
			cb *= chroma;
			cr *= chroma;
			cb_g *= chroma;
			cr_g *= chroma;
			16.0 / 255.0
		}
		Range::Full => 0.0,
	};

	#[rustfmt::skip]
	let uniform = [
		// Column 0: the Y coefficient of R, G, B. Padded to vec4.
		y, y, y, 0.0,
		// Column 1: U (Cb).
		0.0, cb_g, cb, 0.0,
		// Column 2: V (Cr).
		cr, cr_g, 0.0, 0.0,
		// Offsets subtracted from (Y, U, V) before the multiply.
		y_offset, 0.5, 0.5, 0.0,
	];
	uniform
}

#[cfg(test)]
mod tests;

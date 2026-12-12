//! The texture coordinates that sample a picture's visible rectangle, for the
//! MediaCodec encoder's input draw. Kept apart from the draw, which only builds
//! for Android, so the geometry is tested on every host.

use crate::Size;

/// The coordinates sampling the `width` x `height` rectangle at (`left`, `top`)
/// of an `allocation`-sized texture, for a triangle strip covering the viewport
/// from its bottom left, bottom right, top left, then top right.
///
/// An image's first row is texture row zero, while a window surface shows its
/// last framebuffer row at the top, so the top of the viewport samples the top
/// of the picture. A cropped edge is pulled in by one texel so linear filtering
/// never blends in the padding beyond it, as `SurfaceTexture` does.
pub(crate) fn coords(allocation: Size, left: u32, top: u32, width: u32, height: u32) -> [f32; 8] {
	let (s0, s1) = span(left, width, allocation.width);
	let (t_top, t_bottom) = span(top, height, allocation.height);
	[s0, t_bottom, s1, t_bottom, s0, t_top, s1, t_top]
}

/// The normalized start and end of `length` texels from `start` across `whole`.
fn span(start: u32, length: u32, whole: u32) -> (f32, f32) {
	let end = start.saturating_add(length).min(whole);
	let low = if start > 0 { start as f32 + 1.0 } else { 0.0 };
	let high = if end < whole { end as f32 - 1.0 } else { end as f32 };
	let whole = whole.max(1) as f32;
	(low / whole, high / whole)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A whole buffer samples edge to edge, its top row at the top of the viewport.
	#[test]
	fn a_whole_buffer_samples_edge_to_edge() {
		let coords = coords(Size::new(320, 240), 0, 0, 320, 240);
		assert_eq!(coords, [0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0]);
	}

	/// A decoder's 1088-line buffer shows 1080 lines, pulled in by one texel at
	/// the cropped bottom edge only.
	#[test]
	fn a_cropped_edge_is_pulled_in_by_one_texel() {
		let coords = coords(Size::new(1920, 1088), 0, 0, 1920, 1080);
		assert_eq!(coords, [0.0, 1079.0 / 1088.0, 1.0, 1079.0 / 1088.0, 0.0, 0.0, 1.0, 0.0]);
	}

	/// A crop offset into the buffer pulls in both of its cropped edges.
	#[test]
	fn an_offset_crop_pulls_in_both_edges() {
		let coords = coords(Size::new(100, 100), 10, 20, 80, 60);
		assert_eq!(coords[0], 11.0 / 100.0);
		assert_eq!(coords[2], 89.0 / 100.0);
		assert_eq!(coords[1], 79.0 / 100.0);
		assert_eq!(coords[5], 21.0 / 100.0);
	}
}

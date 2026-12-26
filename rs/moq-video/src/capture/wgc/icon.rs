//! Decodes a Windows cursor's bitmaps, apart from the calls that read them.

/// Straight-alpha RGBA from a cursor's two bitmaps, each read as 32-bit BGRA
/// pixels in rows of `width` from the top.
///
/// `mask` is white where the screen shows through, and `color` goes on top. A
/// monochrome cursor keeps both in one bitmap, the mask above the color.
///
/// Windows inverts the screen where `color` lands on a white mask, as a text
/// cursor does. A viewer cannot, so those pixels turn black, with a white
/// outline to show against a dark picture.
pub(super) fn decode(width: usize, color: &[[u8; 4]], mask: &[[u8; 4]]) -> Vec<u8> {
	// The calls do not say whether the color bitmap has alpha. A cursor that
	// showed nothing would be pointless, so all zeros means it has none.
	if color.iter().any(|pixel| pixel[3] != 0) {
		return color.iter().flat_map(|&[b, g, r, a]| [r, g, b, a]).collect();
	}
	let through = |index: usize| mask[index][..3] != [0; 3];
	let inverted = |index: usize| through(index) && color[index][..3] != [0; 3];
	let outline = |index: usize| {
		let column = index % width;
		(column > 0 && inverted(index - 1))
			|| (column + 1 < width && inverted(index + 1))
			|| (index >= width && inverted(index - width))
			|| (index + width < color.len() && inverted(index + width))
	};
	(0..color.len())
		.flat_map(|index| {
			let [b, g, r, _] = color[index];
			if !through(index) {
				[r, g, b, 255]
			} else if inverted(index) {
				[0, 0, 0, 255]
			} else if outline(index) {
				[255; 4]
			} else {
				[0; 4]
			}
		})
		.collect()
}

#[cfg(test)]
mod test;

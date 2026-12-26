use super::*;

const BLACK: [u8; 4] = [0, 0, 0, 0];
const WHITE: [u8; 4] = [255, 255, 255, 0];

#[test]
fn a_color_bitmap_with_alpha_ignores_its_mask() {
	let color = [[1, 2, 3, 4], [5, 6, 7, 0]];
	assert_eq!(decode(2, &color, &[WHITE; 2]), [3, 2, 1, 4, 7, 6, 5, 0]);
}

#[test]
fn a_color_bitmap_without_alpha_shows_where_the_mask_is_black() {
	let color = [[1, 2, 3, 0], BLACK, BLACK];
	assert_eq!(
		decode(3, &color, &[BLACK, BLACK, WHITE]),
		[3, 2, 1, 255, 0, 0, 0, 255, 0, 0, 0, 0]
	);
}

/// The text cursor: a line that inverts the screen, in a transparent square.
#[test]
fn an_inverted_line_turns_black_with_a_white_outline() {
	let mask = [WHITE; 15];
	#[rustfmt::skip]
	let color = [
		BLACK, BLACK, BLACK, BLACK, BLACK,
		BLACK, BLACK, WHITE, BLACK, BLACK,
		BLACK, BLACK, BLACK, BLACK, BLACK,
	];
	let shown: String = decode(5, &color, &mask)
		.as_chunks::<4>()
		.0
		.iter()
		.map(|pixel| match pixel {
			[0, 0, 0, 0] => ' ',
			[0, 0, 0, 255] => '#',
			[255, 255, 255, 255] => 'o',
			_ => '?',
		})
		.collect();
	assert_eq!(shown, concat!("  o  ", " o#o ", "  o  "));
}

/// A line at the left edge outlines nothing at the end of the row above.
#[test]
fn an_outline_stays_in_its_row() {
	let color = [BLACK, BLACK, BLACK, WHITE, BLACK, BLACK];
	let alpha: Vec<u8> = decode(3, &color, &[WHITE; 6])
		.iter()
		.skip(3)
		.step_by(4)
		.copied()
		.collect();
	assert_eq!(alpha, [255, 0, 0, 255, 255, 0]);
}

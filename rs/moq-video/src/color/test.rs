use super::*;

/// A 640x480 rendition of `codec` whose `color` holds the given code points and range.
fn rendition(codec: &str, codes: [Option<u8>; 3], range: Option<Range>) -> VideoConfig {
	let mut catalog = VideoConfig::new(codec.parse::<VideoCodec>().unwrap());
	(catalog.coded_width, catalog.coded_height) = (Some(640), Some(480));
	let mut color = hang::catalog::Color::default();
	[color.primaries, color.transfer, color.matrix] = codes;
	color.range = range;
	catalog.color = Some(color);
	catalog
}

/// Every codec takes the catalog's `color` field by field, over its codec string and that over
/// the size's guess.
#[test]
fn a_catalog_color_outranks_the_codec_string_and_the_guess() {
	const H264: &str = "avc1.42c01e";
	const AV1: &str = "av01.0.04M.08";
	const AV1_HDR: &str = "av01.0.04M.10.0.110.09.16.09.0";
	const VP9: &str = "vp09.00.10.08";
	const VP9_FULL: &str = "vp09.00.10.08.01.06.06.06.01";
	const NONE: [Option<u8>; 3] = [None; 3];
	let bt709 = [Some(1); 3];
	let hdr = Color {
		matrix: Matrix::Bt2020,
		range: Range::Limited,
		primaries: Primaries::Bt2020,
		transfer: Transfer::Pq,
	};

	for (codec, codes, range, expected) in [
		(H264, NONE, None, Color::BT601),
		(H264, bt709, None, Color::BT709),
		(H264, NONE, Some(Range::Full), Color::BT601.with_range(Range::Full)),
		// The string's defaults say nothing, so an SD rendition is not BT.709 for them.
		(AV1, NONE, None, Color::BT601),
		(AV1, bt709, None, Color::BT709),
		(AV1, [Some(9), Some(16), Some(9)], None, hdr),
		(AV1_HDR, NONE, None, hdr),
		(AV1_HDR, bt709, None, Color::BT709),
		(VP9, bt709, None, Color::BT709),
		(VP9_FULL, NONE, None, Color::BT601.with_range(Range::Full)),
		(
			VP9_FULL,
			[None, None, Some(1)],
			None,
			Color {
				matrix: Matrix::Bt709,
				..Color::BT601.with_range(Range::Full)
			},
		),
	] {
		let catalog = rendition(codec, codes, range);
		assert_eq!(
			Color::from_catalog(&catalog),
			Some(expected),
			"{codec} {codes:?} {range:?}"
		);
	}

	let mut unsized_ = rendition(H264, NONE, None);
	(unsized_.coded_width, unsized_.coded_height) = (None, None);
	assert_eq!(
		Color::from_catalog(&unsized_),
		None,
		"nothing declared and no size to guess from"
	);
}

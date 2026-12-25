use kodecs_h264::{AspectRatio, Level, Profile, Restriction, SpsBuilder, Timing};

use super::super::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, Described, declared_color};
use super::*;

const PPS: &[u8] = b"\0\0\0\x01\x68\xee\x3c\x80";
const IDR: &[u8] = b"\0\0\x01\x65\x88\x84\0\0\x03\0\x10";

/// An SD SPS with `vui`, start code included.
fn sps(vui: Option<Vui>) -> Vec<u8> {
	let mut sps = SpsBuilder::new(Profile::new(100), Level::new(30))
		.resolution(640, 480)
		.build()
		.unwrap();
	sps.vui = vui;
	let mut out = Vec::new();
	sps.write(1, &mut out).unwrap();
	out
}

/// A VUI with everything around the video signal an encoder commonly writes.
fn vui(video_signal: Option<VideoSignal>) -> Vui {
	Vui {
		aspect_ratio: Some(AspectRatio {
			idc: 255,
			sar_width: 4,
			sar_height: 3,
		}),
		overscan_appropriate: Some(true),
		video_signal,
		chroma_loc: Some([1, 1]),
		timing: Some(Timing {
			num_units_in_tick: 1,
			time_scale: 60,
			fixed_frame_rate: true,
		}),
		nal_hrd: None,
		vcl_hrd: None,
		low_delay_hrd: false,
		pic_struct_present: true,
		restriction: Some(Restriction {
			motion_vectors_over_pic_boundaries: true,
			max_bytes_per_pic_denom: 0,
			max_bits_per_mb_denom: 0,
			log2_max_mv_length_horizontal: 15,
			log2_max_mv_length_vertical: 15,
			max_num_reorder_frames: 0,
			max_dec_frame_buffering: 1,
		}),
	}
}

fn signal(video_format: u8, full_range: bool, [primaries, transfer, matrix]: [u8; 3]) -> VideoSignal {
	VideoSignal {
		video_format,
		full_range,
		colour: Some(Colour {
			primaries,
			transfer,
			matrix,
		}),
	}
}

fn parse(annexb: &[u8]) -> Sps {
	Sps::parse(&annexb[4..], usize::MAX).unwrap()
}

/// Rewrites an SPS that needs it.
fn tagged(annexb: &[u8], color: Color) -> Vec<u8> {
	let out = rewrite(&annexb[4..], color).unwrap().expect("a rewritten SPS");
	assert_eq!(rewrite(&out[4..], color), Ok(None), "the rewrite is complete");
	out
}

#[test]
fn an_sps_without_a_vui_gains_the_color() {
	let raw = sps(None);
	assert_eq!(declared_color(&raw), None);
	let out = tagged(&raw, Color::BT709);
	assert_eq!(declared_color(&out), Some(BT709_DESCRIBED));
	assert_eq!(out[4], raw[4], "the NAL header");

	// Nothing but the video signal changed.
	let mut parsed = parse(&out);
	let added = parsed.vui.take().unwrap();
	assert_eq!(added.video_signal, Some(signal(5, false, [1, 1, 1])));
	assert_eq!((added.restriction, added.timing), (None, None));
	assert_eq!(parsed, parse(&raw));
}

#[test]
fn a_vui_keeps_its_other_fields() {
	for existing in [
		None,
		// A range without a description, and descriptions left partly unspecified.
		Some(VideoSignal {
			video_format: 1,
			full_range: false,
			colour: None,
		}),
		Some(signal(1, true, [2, 2, 2])),
		Some(signal(1, true, [1, 1, 2])),
		// A complete description of another space, and of the right one in another range.
		Some(signal(1, true, [6, 1, 6])),
		Some(signal(1, false, [1, 1, 1])),
	] {
		let raw = sps(Some(vui(existing)));
		let out = tagged(&raw, Color::BT709.with_range(Range::Full));
		let described = Described {
			full_range: true,
			..BT709_DESCRIBED
		};
		assert_eq!(declared_color(&out), Some(described), "{existing:?}");
		let mut expected = parse(&raw);
		let format = existing.map_or(5, |signal| signal.video_format);
		expected.vui = Some(vui(Some(signal(format, true, [1, 1, 1]))));
		assert_eq!(parse(&out), expected, "{existing:?}");
	}
}

#[test]
fn a_tagged_sps_is_left_alone() {
	// BT.601's matrix and curve each go by more than one code point.
	for codes in [[6, 1, 6], [6, 1, 5], [6, 6, 6]] {
		let raw = sps(Some(vui(Some(signal(5, false, codes)))));
		assert_eq!(rewrite(&raw[4..], Color::BT601), Ok(None), "{codes:?}");
		let unit = Bytes::from([&raw, PPS, IDR].concat());
		let out = SpsColor::new(Color::BT601).declare(unit.clone(), "test");
		assert_eq!(out.as_ptr(), unit.as_ptr(), "passed through without a copy");
		assert_eq!(out, unit);
	}
}

#[test]
fn an_unparseable_sps_fails_and_passes_through() {
	let raw = sps(None);
	let cut = &raw[..6];
	assert!(rewrite(&cut[4..], Color::BT709).is_err());

	let mut color = SpsColor::new(Color::BT709);
	let unit = Bytes::from([cut, PPS, IDR].concat());
	assert_eq!(color.declare(unit.clone(), "test"), unit);
	assert!(
		color.last.as_ref().unwrap().rewritten.is_none(),
		"the failure is cached"
	);
	// A good SPS after it is still rewritten.
	let out = color.declare([&raw, PPS, IDR].concat().into(), "test");
	assert_eq!(declared_color(&out), Some(BT709_DESCRIBED));
}

/// Only the SPS changes: the units around it, their start codes, and access
/// units without one stay byte for byte.
#[test]
fn an_access_unit_keeps_its_other_nal_units() {
	const AUD: &[u8] = b"\0\0\0\x01\x09\x10";
	const DELTA: &[u8] = b"\0\0\0\x01\x41\x9a\x02";
	let raw = sps(None);
	let expected = [AUD, &tagged(&raw, Color::BT601), PPS, IDR].concat();
	let mut color = SpsColor::new(Color::BT601);
	// The second one comes from the cache; the third has a 3-byte start code.
	for raw in [&raw[..], &raw, &raw[1..]] {
		let out = color.declare([AUD, raw, PPS, IDR].concat().into(), "test");
		assert_eq!(out, expected);
		assert_eq!(declared_color(&out), Some(BT601_DESCRIBED));
	}
	let delta = Bytes::from([AUD, DELTA].concat());
	assert_eq!(color.declare(delta.clone(), "test").as_ptr(), delta.as_ptr());
	for odd in [&b""[..], b"\0\0\0\x01", b"\x01\x02"] {
		assert_eq!(color.declare(odd.into(), "test"), odd);
	}
}

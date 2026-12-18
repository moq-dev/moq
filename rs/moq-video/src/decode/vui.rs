//! Color space and field coding signalled in the sequence parameter sets.
//!
//! Most hardware decoders hand back pictures without saying what space they
//! are in, though the stream says so in every keyframe's SPS. Reading it here
//! labels every backend's output the same way, so a transcode re-encodes with
//! the source's own space rather than the guess for whatever size it scaled to.

use bytes::Bytes;
use moq_mux::codec::annexb::NalIterator;

use super::Codec;
use crate::color::{CodePoints, Range};
use crate::{Color, Size};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sequence {
	pub color: Option<Color>,
	pub interlaced: bool,
}

/// The space and field coding the SPS in a keyframe's access unit signals for the pictures that
/// follow it.
///
/// `None` when the access unit carries no SPS, so the previous answer stands.
/// `color` is absent when the SPS signals a space [`Color`] cannot hold (an RGB or
/// YCgCo matrix, a gamma curve), which leaves the pictures unlabelled rather
/// than claiming one they are not in. Several SPSs that disagree are
/// unlabelled too: which one the slices use takes the PPS to know.
pub(super) fn signalled(codec: Codec, access_unit: &Bytes) -> Option<Sequence> {
	if !matches!(codec, Codec::H264 | Codec::H265) {
		return None;
	}
	let mut buf = access_unit.clone();
	let mut nals = NalIterator::new(&mut buf);
	let mut signalled = None;
	for nal in nals.by_ref() {
		// The iterator repeats an error rather than advancing past it, and a
		// malformed access unit is the backend's to reject.
		let Ok(nal) = nal else { return signalled };
		merge(&mut signalled, sps(codec, &nal));
	}
	if let Ok(Some(nal)) = nals.flush() {
		merge(&mut signalled, sps(codec, &nal));
	}
	signalled
}

/// Fold one NAL unit's answer into the access unit's.
fn merge(signalled: &mut Option<Sequence>, nal: Option<Sequence>) {
	*signalled = match (*signalled, nal) {
		(previous, None) => previous,
		(None, current) => current,
		(Some(previous), Some(current)) => Some(Sequence {
			color: previous.color.filter(|color| Some(*color) == current.color),
			interlaced: previous.interlaced || current.interlaced,
		}),
	};
}

/// The space one NAL unit signals, when it is an SPS.
///
/// An SPS this cannot read leaves the pictures unlabelled rather than keeping
/// the previous space, which would claim one the stream may no longer be in.
fn sps(codec: Codec, nal: &[u8]) -> Option<Sequence> {
	match codec {
		Codec::H264 => h264(nal),
		Codec::H265 => h265(nal).map(|color| Sequence {
			color,
			interlaced: false,
		}),
		_ => None,
	}
}

fn h264(nal: &[u8]) -> Option<Sequence> {
	// The forbidden zero bit clear, and nal_unit_type 7 (H.264 7.3.1).
	if nal.first()? & 0x9f != 7 {
		return None;
	}
	// The decoder already holds the whole unit, so it needs no budget here.
	let Ok(kodecs_h264::SpsMetadata {
		frame_mbs_only,
		vui,
		width,
		height,
		..
	}) = kodecs_h264::SpsMetadata::parse(nal, usize::MAX)
	else {
		return Some(Sequence::default());
	};
	let interlaced = !frame_mbs_only;
	let Ok(vui) = vui else {
		return Some(Sequence {
			color: None,
			interlaced,
		});
	};
	// Absent, the range flag is 0 (limited) and the description unspecified (E.2.1).
	let signal = vui.and_then(|vui| vui.video_signal);
	let range = range(signal.is_some_and(|signal| signal.full_range));
	let codes = signal.and_then(|signal| signal.colour).map(|colour| CodePoints {
		primaries: colour.primaries,
		transfer: colour.transfer,
		matrix: colour.matrix,
	});
	Some(Sequence {
		color: Color::from_code_points(codes, range, Size::new(width, height)),
		interlaced,
	})
}

fn h265(nal: &[u8]) -> Option<Option<Color>> {
	// The type is the six bits after the forbidden zero bit (H.265 7.3.1.2); 33 is SPS_NUT.
	if (nal.first()? >> 1) & 0x3f != 33 {
		return None;
	}
	let Ok(sps) = kodecs_h265::Sps::parse(nal, usize::MAX) else {
		return Some(None);
	};
	let visible = sps.visible_rectangle();
	// Absent, the range flag is 0 (limited) and the description unspecified (E.3.1).
	let vui = &sps.vui_parameters;
	let signal = sps.vui_parameters_present_flag && vui.video_signal_type_present_flag;
	let range = range(signal && vui.video_full_range_flag);
	let codes = (signal && vui.colour_description_present_flag).then_some(CodePoints {
		primaries: vui.colour_primaries,
		transfer: vui.transfer_characteristics,
		matrix: vui.matrix_coeffs,
	});
	Some(Color::from_code_points(
		codes,
		range,
		Size::new(visible.max.x - visible.min.x, visible.max.y - visible.min.y),
	))
}

fn range(full: bool) -> Range {
	match full {
		true => Range::Full,
		false => Range::Limited,
	}
}

/// An H.265 SPS signalling BT.2020 and PQ (moq-mux's `SPS_HDR10`, a 64x64 x265 encode).
#[cfg(test)]
pub(super) const SPS_HDR10: &[u8] = &[
	0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0,
	0x20, 0x81, 0x04, 0xd9, 0x65, 0x65, 0x4a, 0x4c, 0x2f, 0x01, 0x6a, 0x12, 0x20, 0x12, 0x08, 0x00, 0x00, 0x03, 0x00,
	0x08, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x40,
];

/// An H.265 SPS with no colour description, at 1280x720 (moq-mux's `SPS_NVENC`).
#[cfg(test)]
pub(super) const SPS_NVENC: &[u8] = &[
	0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0xa0,
	0x02, 0x80, 0x80, 0x2e, 0x1f, 0x13, 0x96, 0x5d, 0x29, 0x08, 0x46, 0x45, 0xd5, 0x0c, 0x04, 0x04, 0x00, 0x00, 0x03,
	0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf1, 0x80, 0x17, 0x79, 0x44, 0x00, 0x02, 0xdc, 0x6c, 0x00, 0x00, 0x2d, 0xc6,
	0xc0, 0x40,
];

#[cfg(test)]
mod tests {
	use super::*;

	fn signalled(codec: Codec, unit: &Bytes) -> Option<Option<Color>> {
		super::signalled(codec, unit).map(|s| s.color)
	}

	#[test]
	fn other_codecs_and_nals_signal_nothing() {
		// A lone H.264 PPS: no SPS, so the previous answer stands.
		let pps = Bytes::from_static(&[0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80]);
		assert_eq!(signalled(Codec::H264, &pps), None);
		assert_eq!(signalled(Codec::Vp9, &pps), None);
		// Not Annex-B at all: the start-code scan gives up rather than spinning.
		assert_eq!(signalled(Codec::H264, &Bytes::from_static(b"not annex b")), None);
	}

	/// An empty NAL, from a doubled or trailing start code, is not an SPS.
	#[test]
	fn empty_nals_signal_nothing() {
		for codec in [Codec::H264, Codec::H265] {
			for unit in [
				&[0, 0, 1][..],
				&[0, 0, 0, 1, 0, 0, 1, 0x68, 0xce, 0x38, 0x80],
				&[0, 0, 1, 0x68, 0, 0, 1],
			] {
				assert_eq!(
					signalled(codec, &Bytes::copy_from_slice(unit)),
					None,
					"{codec:?} {unit:?}"
				);
			}
		}
	}

	/// Two SPSs that disagree leave the pictures unlabelled, since which one the
	/// slices use takes the PPS to know; two that agree keep their space.
	#[test]
	#[cfg(feature = "openh264")]
	fn disagreeing_sps_clear_the_label() {
		use crate::encode::{Backend, Config, Encoder};
		use crate::{Frame, I420, Surface};

		let size = Size::new(64, 64);
		let keyframe = |color: Color| {
			let mut encoder = Encoder::new(&Config {
				backend: Backend::Software,
				color: Some(color),
				..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
			})
			.unwrap();
			encoder.cut().unwrap();
			let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
			let frame = Frame::new(
				moq_net::Timestamp::from_micros(0).unwrap(),
				Surface::I420(i420.with_color(color)),
			);
			encoder.encode_all(&frame).unwrap().remove(0).payload
		};
		let both = |first: Color, second: Color| {
			let mut unit = keyframe(first).to_vec();
			unit.extend_from_slice(&keyframe(second));
			signalled(Codec::H264, &Bytes::from(unit))
		};
		assert_eq!(both(Color::BT709, Color::BT601), Some(None));
		assert_eq!(both(Color::BT709, Color::BT709), Some(Some(Color::BT709)));
	}

	/// A camera's H.265 SPS with zeroed colour fields (moq-mux's
	/// `SPS_ZERO_COLOUR`), whose identity matrix [`Color`] cannot hold, leaves
	/// pictures unlabelled rather than keeping whatever space came before.
	#[test]
	fn a_zeroed_colour_description_clears_the_label() {
		let mut unit = vec![0, 0, 0, 1];
		unit.extend_from_slice(&[
			0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
			0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x8a, 0xad, 0x3b, 0xa2, 0x4b, 0xb9, 0x08, 0x00, 0x00, 0x03,
			0x00, 0x20, 0x05, 0x26, 0x5c, 0x00, 0x33, 0x7f, 0x98, 0x01,
		]);
		assert_eq!(signalled(Codec::H265, &Bytes::from(unit)), Some(None));
	}

	/// Hostile SPS fields clear the label.
	#[test]
	fn overflowing_h265_sps_clear_the_label() {
		for input in [
			&include_bytes!("../../../moq-mux/fuzz/regressions/annexb/scuffle-h265-transform-depth")[..],
			&include_bytes!("../../../moq-mux/fuzz/regressions/annexb/hevc-sps-exp-golomb-64-zeros")[..],
			&include_bytes!("../../../moq-mux/fuzz/regressions/annexb/scuffle-expgolomb")[..],
		] {
			// The corpus's first byte selects the codec and write size, ahead of the Annex-B data.
			let unit = Bytes::copy_from_slice(&input[1..]);
			assert_eq!(signalled(Codec::H265, &unit), Some(None));
		}
	}

	/// An H.265 VUI's colour description labels the pictures over the size guess
	/// (moq-mux's `SPS_HDR10`, a 64x64 x265 encode signalling BT.2020 and PQ,
	/// where the guess would be BT.601). Without one, the guess stands (moq-mux's
	/// `SPS_NVENC`, 1280x720).
	#[test]
	fn an_h265_vui_names_the_space() {
		use crate::color::{Matrix, Primaries, Transfer};

		let annexb = |nal: &[u8]| Bytes::from([&[0, 0, 0, 1], nal].concat());
		let hdr10 = annexb(SPS_HDR10);
		let pq = Color {
			matrix: Matrix::Bt2020,
			range: Range::Limited,
			primaries: Primaries::Bt2020,
			transfer: Transfer::Pq,
		};
		assert_eq!(signalled(Codec::H265, &hdr10), Some(Some(pq)));

		let nvenc = annexb(SPS_NVENC);
		assert_eq!(signalled(Codec::H265, &nvenc), Some(Some(Color::BT709)));
	}
}

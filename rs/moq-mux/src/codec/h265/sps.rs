//! H.265 sequence parameter sets (ITU-T H.265 7.3.2.2.1), read with kodecs-h265.
//!
//! Real encoders break constraints deep in the SPS: a complete SPS whose VUI values the parser
//! refuses still leaves the fields before it, which the codec string, coded size and hvcC header
//! need, so [`Sps::parse_or_head`] falls back to them. Cameras also ship `matrix_coeffs` 0 on 4:2:0,
//! which E.3.1 forbids and libavcodec and GStreamer decode anyway; such a colour description
//! reads as absent here, while the rest of the VUI stands.

use kodecs_h264::BitReader;

use super::{Error, Result};

type ReadResult<T> = std::result::Result<T, kodecs_h264::Error>;

/// An SPS with its cropped picture size and any parsed VUI signal.
#[derive(Debug, Clone)]
pub struct Sps {
	/// The parsed SPS. Without its VUI when the VUI or what follows it was refused.
	pub(crate) sps: kodecs_h265::Sps,
	constraint_flags: [u8; 6],
}

/// The colour code points and range signalled by an H.265 VUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSignal {
	/// The colour primaries code point.
	pub primaries: u8,
	/// The transfer characteristics code point.
	pub transfer: u8,
	/// The matrix coefficients code point.
	pub matrix: u8,
	/// Whether the samples use the full numeric range.
	pub full_range: bool,
}

impl Sps {
	/// Parse a complete SPS NAL unit, including its header, refusing any invalid or truncated field.
	pub fn parse(nal: &[u8]) -> Result<Self> {
		let sps = kodecs_h265::Sps::parse(nal, usize::MAX).map_err(|_| Error::SpsParse)?;
		Self::from_parsed(nal, sps)
	}

	/// Return the picture size inside its conformance window.
	pub fn size(&self) -> (u32, u32) {
		let visible = self.sps.visible_rectangle();
		(visible.max.x - visible.min.x, visible.max.y - visible.min.y)
	}

	/// Return the VUI's video signal when present.
	///
	/// A colour description that breaks E.3.1's `matrix_coeffs` constraints reads as absent: identity
	/// (0) needs 4:4:4 at one bit depth, and YCgCo (8) one bit depth, or 4:4:4 with chroma a bit
	/// deeper.
	pub fn video_signal(&self) -> Option<VideoSignal> {
		let sps = &self.sps;
		let vui = &sps.vui_parameters;
		if !sps.vui_parameters_present_flag || !vui.video_signal_type_present_flag {
			return None;
		}
		let (luma, chroma) = (sps.bit_depth_luma_minus8, sps.bit_depth_chroma_minus8);
		let yuv444 = sps.chroma_format_idc == 3;
		let matrix = vui.matrix_coeffs;
		let valid = (matrix != 0 || (luma == chroma && yuv444))
			&& (matrix != 8 || luma == chroma || (chroma == luma + 1 && yuv444));
		if !valid {
			return None;
		}
		// kodecs-h265 fills an absent colour description with 2, unspecified (E.3.1).
		Some(VideoSignal {
			primaries: vui.colour_primaries,
			transfer: vui.transfer_characteristics,
			matrix,
			full_range: vui.video_full_range_flag,
		})
	}

	/// Parse an SPS NAL unit, falling back to the fields before its VUI when the VUI's values are
	/// refused. A truncated SPS is refused either way.
	pub(crate) fn parse_or_head(nal: &[u8]) -> Result<Self> {
		let sps = kodecs_h265::Sps::parse(nal, usize::MAX)
			.inspect_err(|err| tracing::warn!(?err, "H.265 SPS refused; using the fields before its VUI"))
			.or_else(|_| kodecs_h265::Sps::parse_without_vui(nal, usize::MAX))
			.map_err(|_| Error::SpsParse)?;
		Self::from_parsed(nal, sps)
	}

	/// The colour the VUI's video signal type carries.
	pub(crate) fn color(&self) -> Option<hang::catalog::Color> {
		let signal = self.video_signal()?;
		// Unspecified code points in limited range are what an absent signal infers (E.3.1), so
		// only a departure from them was signalled. A stream that signals limited range and
		// nothing else reads as unsignalled, which a renderer assumes anyway.
		if (signal.primaries, signal.transfer, signal.matrix, signal.full_range) == (2, 2, 2, false) {
			return None;
		}
		crate::codec::color::cicp(
			signal.primaries,
			signal.transfer,
			signal.matrix,
			Some(signal.full_range),
		)
	}

	/// `sps_max_num_reorder_pics` at the highest sub-layer.
	pub(crate) fn reorder_depth(&self) -> u32 {
		let highest = usize::from(self.sps.max_sub_layers_minus1);
		self.sps.max_num_reorder_pics[highest].into()
	}

	/// The VUI's sample aspect ratio, when signalled with a registered `aspect_ratio_idc` or as a
	/// SAR.
	pub(crate) fn sample_aspect(&self) -> Option<(u32, u32)> {
		let vui = self.vui()?;
		if !vui.aspect_ratio_info_present_flag {
			return None;
		}
		match vui.aspect_ratio_idc {
			// EXTENDED_SAR
			255 => Some((vui.sar_width.into(), vui.sar_height.into())),
			idc => crate::codec::video::sample_aspect(idc),
		}
	}

	/// One picture's duration at the highest sub-layer as `(units, scale)`, when the HRD
	/// parameters fix the picture rate within the CVS (E.3.2). Without that the VUI tick only
	/// bounds the rate from above.
	pub(crate) fn period(&self) -> Option<(u64, u64)> {
		let vui = self.vui()?;
		if !vui.timing_info_present_flag {
			return None;
		}
		let highest = vui.hrd.sub_layers.last()?;
		if !highest.fixed_pic_rate_within_cvs_flag {
			return None;
		}
		let elemental = u64::from(highest.elemental_duration_in_tc_minus1) + 1;
		let units = elemental.checked_mul(u64::from(vui.num_units_in_tick))?;
		Some((units, u64::from(vui.time_scale)))
	}

	/// The HRD the VUI declares at the highest sub-layer: the NAL HRD's last schedule, or the VCL
	/// HRD's when that is all there is.
	pub(crate) fn hrd(&self) -> Option<crate::codec::video::Hrd> {
		let vui = self.vui()?;
		let highest = vui.hrd.sub_layers.last()?;
		let spec = highest.nal.last().or(highest.vcl.last())?;
		// (E-75) and (E-76).
		Some(crate::codec::video::Hrd {
			bit_rate: (u64::from(spec.bit_rate_value_minus1) + 1) << (6 + u32::from(vui.hrd.bit_rate_scale)),
			cpb_size: (u64::from(spec.cpb_size_value_minus1) + 1) << (4 + u32::from(vui.hrd.cpb_size_scale)),
		})
	}

	fn from_parsed(nal: &[u8], sps: kodecs_h265::Sps) -> Result<Self> {
		// kodecs-h265 exposes individual flags but skips reserved bits. The first 12 RBSP
		// bytes need at most one emulation prevention byte per two payload bytes.
		let payload = nal.get(2..).ok_or(Error::SpsParse)?;
		let (rbsp, _) = kodecs_h264::unescape_prefix(&payload[..payload.len().min(18)]);
		// One SPS header byte, then five profile, tier and compatibility bytes (7.3.3).
		let constraint_flags = *rbsp
			.get(6..)
			.and_then(|bytes| bytes.first_chunk())
			.ok_or(Error::SpsParse)?;
		Ok(Self { sps, constraint_flags })
	}

	/// All 48 general_constraint_indicator_flags bits in bitstream order.
	pub(crate) fn constraint_flags(&self) -> [u8; 6] {
		self.constraint_flags
	}

	/// The general profile's `general_profile_compatibility_flag`s, the first in the high bit.
	pub(crate) fn profile_compatibility_flags(&self) -> [u8; 4] {
		self.sps
			.profile_tier_level
			.general
			.profile_compatibility_flags()
			.to_be_bytes()
	}

	/// The VUI, when the SPS carries one that parsed.
	fn vui(&self) -> Option<&kodecs_h265::Vui> {
		self.sps.vui_parameters_present_flag.then_some(&self.sps.vui_parameters)
	}
}

/// Read `sps_seq_parameter_set_id` from an SPS RBSP (the payload after the NAL header) in layer
/// `layer`, whose `nuh_layer_id` picks the layout (F.7.3.2.2.1).
pub(crate) fn id(r: &mut BitReader<'_>, layer: u8) -> ReadResult<u32> {
	r.skip_bits(4)?;
	let max_sub_layers_minus1 = r.read_bits(3)? as u8;
	// MultiLayerExtSpsFlag: an enhancement layer's SPS that inherits its profile_tier_level.
	if layer > 0 && max_sub_layers_minus1 == 7 {
		return r.read_ue_max(15);
	}
	r.skip_bits(1)?;
	r.skip_bits(96)?; // the general profile's 88 bits and general_level_idc
	skip_sub_layers(r, max_sub_layers_minus1)?;
	r.read_ue_max(15)
}

/// Skip the sub-layer half of profile_tier_level (7.3.3), which follows `general_level_idc`.
fn skip_sub_layers(r: &mut BitReader<'_>, max_sub_layers_minus1: u8) -> ReadResult<()> {
	// 7.4.3.2.1: at most 7 sub-layers.
	if max_sub_layers_minus1 > 6 {
		return Err(kodecs_h264::Error::Range);
	}
	let sub_layers = usize::from(max_sub_layers_minus1);
	let mut present = [(false, false); 6];
	for flags in &mut present[..sub_layers] {
		*flags = (r.read_bit()?, r.read_bit()?);
	}
	if sub_layers > 0 {
		r.skip_bits((2 * (8 - u32::from(max_sub_layers_minus1))) as usize)?;
	}
	for &(profile, level) in &present[..sub_layers] {
		// A sub-layer profile is the same 88 bits as the general one; sub_layer_level_idc is 8.
		r.skip_bits((88 * u32::from(profile) + 8 * u32::from(level)) as usize)?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::super::fixtures;
	use super::*;

	/// The fields callers read, from x265's HDR10 and B-pyramid encodes and nvenc's anamorphic one.
	#[test]
	fn fixtures_read_their_fields() {
		let hdr10 = Sps::parse(fixtures::SPS_HDR10).unwrap();
		assert_eq!(hdr10.size(), (64, 64));
		assert_eq!(
			hdr10.video_signal(),
			Some(VideoSignal {
				primaries: 9,
				transfer: 16,
				matrix: 9,
				full_range: false,
			})
		);
		assert_eq!(hdr10.constraint_flags(), [0x90, 0, 0, 0, 0, 0]);
		assert_eq!(hdr10.profile_compatibility_flags(), [0x20, 0, 0, 0]);

		let pyramid = Sps::parse(fixtures::SPS_PYRAMID).unwrap();
		assert_eq!(pyramid.reorder_depth(), 2);
		assert_eq!(pyramid.period(), Some((1, 25)));
		assert!(pyramid.hrd().is_some());

		let anamorphic = Sps::parse(fixtures::SPS_ANAMORPHIC).unwrap();
		assert_eq!(anamorphic.size(), (1440, 1080));
		assert_eq!(anamorphic.sample_aspect(), Some((4, 3)));
	}

	/// Zeroed VUI colour fields on 4:2:0 break E.3.1: the colour reads as absent, and the rest of
	/// the SPS stands.
	#[test]
	fn zeroed_colour_description_reads_as_absent() {
		let sps = Sps::parse(fixtures::SPS_ZERO_COLOUR).unwrap();
		assert_eq!(sps.size(), (1920, 1080));
		assert_eq!(sps.video_signal(), None);
		assert_eq!(sps.color(), None);
	}

	/// The fallback covers a refused VUI, not a refused field before it or a truncated SPS.
	#[test]
	fn the_fields_before_the_vui_must_parse() {
		assert!(Sps::parse_or_head(&fixtures::SPS[..8]).is_err());
		assert!(Sps::parse(fixtures::SPS).unwrap().vui().is_some());
		assert!(Sps::parse_or_head(&fixtures::SPS[..fixtures::SPS.len() - 6]).is_err());
		assert!(Sps::parse_or_head(fixtures::PPS).is_err());
		assert!(Sps::parse_or_head(fixtures::VPS).is_err());
		// TemporalId 1, then a single sub-layer without temporal nesting.
		for (index, byte) in [(1, 0x02), (2, 0x00)] {
			let mut nal = fixtures::SPS_ZERO_COLOUR.to_vec();
			nal[index] = byte;
			assert!(Sps::parse_or_head(&nal).is_err());
		}
	}

	/// The id peek agrees with the parser, and reads an enhancement layer's SPS that inherits its
	/// profile_tier_level, whose id follows `sps_ext_or_max_sub_layers_minus1`.
	fn read_id(nal: &[u8], layer: u8) -> ReadResult<u32> {
		let rbsp = crate::codec::annexb::rbsp_prefix(nal, 2);
		id(&mut BitReader::new(&rbsp)?, layer)
	}

	#[test]
	fn ids() {
		for nal in [
			fixtures::SPS,
			fixtures::SPS_HDR10,
			fixtures::SPS_PYRAMID,
			fixtures::SPS_NVENC,
			fixtures::SPS_ANAMORPHIC,
			fixtures::MV_SPS,
		] {
			let sps = Sps::parse(nal).unwrap();
			let id = read_id(nal, 0).unwrap();
			assert_eq!(id, u32::from(sps.sps.seq_parameter_set_id));
		}
		let nal = fixtures::MV_SPS_LAYER1;
		assert_eq!(read_id(nal, 1).unwrap(), 1);
		assert!(read_id(nal, 0).is_err());
	}
}

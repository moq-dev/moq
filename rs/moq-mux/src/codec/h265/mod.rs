//! H.265 / HEVC.
//!
//! The H.265 analogue of [`crate::codec::h264`]. Parses SPS NAL units
//! and HEVCDecoderConfigurationRecord blobs. The [`Hvc1`] transmuxer
//! rewrites Annex-B input (inline VPS/SPS/PPS) as length-prefixed NALU
//! + out-of-band hvcC. [`Export`] is the single-rendition Annex-B
//!   exporter; [`Import`] takes either shape, driven by a
//!   [`Split`] for hev1 or by `hvc1_frame` for hvc1.

mod export;
mod import;
mod split;
mod sps;

pub use export::*;
pub use import::*;
pub use split::*;
pub(crate) use sps::Sps;

use bytes::{Buf, Bytes, BytesMut};

use crate::codec::annexb::{InBandCodec, ParameterSets};
pub(crate) use sps::id as sps_id;

/// Wrap one hvc1 (length-prefixed NALU) access unit as a single
/// [`Frame`](crate::container::Frame), with the keyframe flag set when it
/// carries an IRAP NAL.
///
/// hvc1 is not a stream: each access unit arrives whole with its NALU
/// `length_size` known out-of-band from the hvcC (`super::Hvcc::parse(hvcc).length_size`).
/// The payload is passed through verbatim.
pub(crate) fn hvc1_frame(
	data: impl moq_net::IntoBytes,
	length_size: usize,
	pts: moq_net::Timestamp,
) -> crate::Result<crate::container::Frame> {
	let keyframe = hvc1_is_keyframe(data.as_ref(), length_size);
	Ok(crate::container::Frame {
		timestamp: pts,
		decode: None,
		payload: data.into_bytes(),
		keyframe,
		duration: None,
	})
}

/// Detect whether an hvc1-shaped (length-prefixed) buffer contains an IRAP slice.
fn hvc1_is_keyframe(data: &[u8], length_size: usize) -> bool {
	let Ok(nals) = crate::codec::annexb::length_prefixed_nals(data, length_size) else {
		return false;
	};
	nals.map_while(std::result::Result::ok)
		.any(|nal| nal.first().is_some_and(|header| NalType::of(*header).is_irap()))
}

/// Whether an hvc1-shaped (length-prefixed) access unit is a RADL picture: one that leads its
/// IRAP but references only it, so it decodes wherever that IRAP does (H.265 8.1.2).
pub(crate) fn hvc1_is_radl(data: &[u8], length_size: usize) -> bool {
	let Ok(nals) = crate::codec::annexb::length_prefixed_nals(data, length_size) else {
		return false;
	};
	// RADL_N and RADL_R; types below 32 are slices.
	let mut slices = (nals.map_while(std::result::Result::ok))
		.filter_map(|nal| nal.first().map(|header| (header >> 1) & 0x3f))
		.filter(|kind| *kind < 32)
		.peekable();
	slices.peek().is_some() && slices.all(|kind| matches!(kind, 6 | 7))
}

/// A NAL unit's `nuh_layer_id`, the six bits across both header bytes; `None` when it is shorter
/// than its header.
pub(crate) fn layer_id(nal: &[u8]) -> Option<u8> {
	match nal {
		[first, second, ..] => Some(((first & 0x01) << 5) | (second >> 3)),
		_ => None,
	}
}

/// True for a base-layer NAL unit (`nuh_layer_id` 0). An enhancement layer's SPS (MV-HEVC,
/// SHVC) has another layout (H.265 F.7.3.2.2.1), so only the base layer's configures a rendition.
pub(crate) fn is_base_layer(nal: &[u8]) -> bool {
	layer_id(nal) == Some(0)
}

/// The first base-layer SPS among a stream's or record's SPS NAL units: `None` when there are
/// none, and an error when every one is an enhancement layer's.
pub(crate) fn base_sps<'a, T: AsRef<[u8]> + ?Sized + 'a>(
	sps: impl IntoIterator<Item = &'a T>,
) -> Result<Option<&'a T>> {
	let mut any = false;
	for nal in sps {
		if is_base_layer(nal.as_ref()) {
			return Ok(Some(nal));
		}
		any = true;
	}
	match any {
		true => Err(Error::NoBaseLayerSps),
		false => Ok(None),
	}
}

/// An H.265 `nal_unit_type` (ITU-T H.265 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NalType(pub u8);

impl NalType {
	pub const VPS: Self = Self(32);
	pub const SPS: Self = Self(33);
	pub const PPS: Self = Self(34);
	pub const AUD: Self = Self(35);
	pub const PREFIX_SEI: Self = Self(39);
	pub const SUFFIX_SEI: Self = Self(40);

	/// The type in a NAL unit's first header byte, after the forbidden zero bit.
	pub fn of(header: u8) -> Self {
		Self((header >> 1) & 0x3f)
	}

	/// True for the IRAP (intra random access point) types, the ones that open a group: BLA,
	/// IDR, and CRA, without the reserved IRAP types. HEVC random access is broader than H.264's
	/// single IDR type.
	pub fn is_irap(self) -> bool {
		(16..=21).contains(&self.0)
	}
}

/// H.265 parsing and transform errors.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The NAL unit ends before its required header or slice fields.
	#[error("NAL unit is too short")]
	NalTooShort,

	/// The named parameter set length exceeds the hvcC length field.
	#[error("{0} too large for hvcC length field ({1} > {max})", max = u16::MAX)]
	NalTooLargeForHvcc(&'static str, usize),

	/// The number of parameter sets of the named type exceeds the hvcC limit.
	#[error("too many {0} for hvcC ({1} > {max})", max = u16::MAX)]
	TooManyNals(&'static str, usize),

	/// The NAL payload length does not fit a four-byte prefix.
	#[error("NAL too large for 4-byte length prefix")]
	NalTooLarge,

	/// The SPS NAL could not be parsed.
	#[error("failed to parse SPS NAL unit")]
	SpsParse,

	/// The SPS does not declare a level_idc.
	#[error("missing level_idc in SPS")]
	MissingLevelIdc,

	/// The NAL header sets the forbidden_zero_bit.
	#[error("forbidden zero bit is not zero")]
	ForbiddenZeroBit,

	/// The stream has not supplied its decoder configuration.
	#[error("not initialized")]
	NotInitialized,

	/// A frame arrived before the SPS.
	#[error("expected SPS before any frames")]
	MissingSps,

	/// The access unit has no timestamp.
	#[error("missing timestamp")]
	MissingTimestamp,

	/// The HEVCDecoderConfigurationRecord is shorter than its required header.
	#[error("HEVCDecoderConfigurationRecord too short")]
	HvccTooShort,

	/// The HEVCDecoderConfigurationRecord ends before its declared parameter sets.
	#[error("HEVCDecoderConfigurationRecord truncated")]
	HvccTruncated,

	/// The named hvc1 rendition lacks a VPS, SPS, or PPS in its description.
	#[error("hvc1 description for rendition {name:?} is missing VPS, SPS, or PPS (vps={vps}, sps={sps}, pps={pps})")]
	MissingParamSets {
		/// The rendition name.
		name: String,
		/// The number of VPS NAL units in the description.
		vps: usize,
		/// The number of SPS NAL units in the description.
		sps: usize,
		/// The number of PPS NAL units in the description.
		pps: usize,
	},

	/// Parsing or transforming the Annex B stream failed.
	#[error("annexb: {0}")]
	Annexb(#[from] crate::codec::annexb::Error),

	/// Every SPS belongs to an enhancement layer (`nuh_layer_id` > 0); only the base layer imports.
	#[error("no base-layer SPS: every SPS has nuh_layer_id > 0")]
	NoBaseLayerSps,
}

/// A result using this module's error type.
pub type Result<T> = std::result::Result<T, Error>;

/// The parameter sets carried out-of-band in an HEVCDecoderConfigurationRecord,
/// split by NAL type.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Hvcc {
	/// NALU length size in bytes (typically 4).
	pub length_size: usize,
	/// VPS NAL units carried out-of-band in the record.
	pub vps: Vec<Bytes>,
	/// SPS NAL units carried out-of-band in the record.
	pub sps: Vec<Bytes>,
	/// PPS NAL units carried out-of-band in the record.
	pub pps: Vec<Bytes>,
}

impl Hvcc {
	/// Parse an HEVCDecoderConfigurationRecord, sorting the VPS/SPS/PPS NAL units
	/// by type. The HEVC analogue of [`super::h264::Avcc::parse`].
	pub fn parse(hvcc: &[u8]) -> Result<Self> {
		let record = decode_hvcc(hvcc)?;

		let mut vps = Vec::new();
		let mut sps = Vec::new();
		let mut pps = Vec::new();
		for array in record.arrays {
			let list = match NalType(array.nal_unit_type) {
				NalType::VPS => &mut vps,
				NalType::SPS => &mut sps,
				NalType::PPS => &mut pps,
				_ => continue,
			};
			list.extend(array.nalus.into_iter().map(Bytes::from));
		}

		Ok(Self {
			length_size: usize::from(record.length_size_minus_one) + 1,
			vps,
			sps,
			pps,
		})
	}
}

/// Build a catalog [`VideoConfig`](hang::catalog::VideoConfig) for the `hvc1`
/// shape from an HEVCDecoderConfigurationRecord (hvcC).
///
/// The H.265 analogue of [`crate::codec::h264::Avcc::parse`] feeding a
/// `VideoConfig`. Used by the enhanced-RTMP / FLV importer, where the hvcC
/// arrives out of band in the sequence-header tag and the coded samples are
/// already length-prefixed NALU, so the record passes straight through as the
/// catalog `description` (`in_band: false`).
pub(crate) fn config_from_hvcc(hvcc: &[u8]) -> Result<hang::catalog::VideoConfig> {
	let params = Hvcc::parse(hvcc)?;
	let sps_nal = base_sps(&params.sps)?.ok_or(Error::MissingSps)?;
	let mut config = config_from_sps(sps_nal, false)?;
	config.description = Some(Bytes::copy_from_slice(hvcc));
	Ok(config)
}

/// Copy the frame rate, bitrate, display aspect, colour, reorder depth, and jitter from a decoded
/// hvcC's first base-layer SPS.
///
/// An hev1 record may list no SPS, leaving them unset.
pub(crate) fn apply_hvcc_sps(hvcc: &mp4_atom::Hvcc, config: &mut hang::catalog::VideoConfig) -> Result<()> {
	let sps = hvcc
		.arrays
		.iter()
		.filter(|array| NalType(array.nal_unit_type) == NalType::SPS)
		.flat_map(|array| &array.nalus);
	let Some(sps) = base_sps(sps)? else {
		return Ok(());
	};
	let metadata = config_from_sps(sps, false)?;
	config.framerate = metadata.framerate;
	config.bitrate = metadata.bitrate;
	config.display_aspect_width = metadata.display_aspect_width;
	config.display_aspect_height = metadata.display_aspect_height;
	config.color = metadata.color;
	config.reorder = metadata.reorder;
	config.jitter = metadata.jitter;
	Ok(())
}

/// Resolve either sample framing from the same SPS dimensions and VUI metadata.
pub(crate) fn config_from_sps(sps_nal: &[u8], in_band: bool) -> Result<hang::catalog::VideoConfig> {
	Ok(config_from_parsed_sps(&Sps::parse_or_head(sps_nal)?, in_band))
}

/// Resolve a parsed SPS without reading the NAL again.
pub(crate) fn config_from_parsed_sps(sps: &Sps, in_band: bool) -> hang::catalog::VideoConfig {
	let ptl = &sps.sps.profile_tier_level;
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::H265 {
		in_band,
		profile_space: ptl.general.profile_space,
		profile_idc: ptl.general.profile_idc,
		profile_compatibility_flags: sps.profile_compatibility_flags(),
		tier: match ptl.general.tier_flag {
			true => hang::catalog::Tier::High,
			false => hang::catalog::Tier::Main,
		},
		level_idc: ptl.general_level_idc,
		constraint_flags: sps.constraint_flags(),
	});
	let (width, height) = sps.size();
	config.coded_width = Some(width);
	config.coded_height = Some(height);
	config.bitrate = sps.hrd().and_then(|hrd| hrd.bitrate());
	config.framerate = sps.period().map(|(units, scale)| scale as f64 / units as f64);
	let display_aspect = sps
		.sample_aspect()
		.and_then(|sample| crate::codec::video::display_aspect(width, height, sample));
	config.display_aspect_width = display_aspect.map(|(width, _)| width);
	config.display_aspect_height = display_aspect.map(|(_, height)| height);
	config.color = sps.color();
	config.reorder = u8::try_from(sps.reorder_depth())
		.ok()
		.filter(|depth| u32::from(*depth) <= crate::codec::video::max_reorder(&config));
	config.jitter = config.reorder.and_then(|depth| {
		crate::codec::video::Reorder {
			depth: depth.into(),
			period: sps.period(),
		}
		.jitter()
	});
	config
}

/// The picture size an SPS NAL (header included) declares, inside its conformance window. `None`
/// when it fails to parse.
pub(crate) fn sps_size(nal: &[u8]) -> Option<(u32, u32)> {
	Some(Sps::parse_or_head(nal).ok()?.size())
}

/// The reordering an SPS NAL unit declares for its highest sub-layer: `sps_max_num_reorder_pics`,
/// and the picture period when the VUI's HRD parameters fix the picture rate within the CVS
/// (ITU-T H.265 E.3.2).
///
/// `None` when the SPS fails to parse.
pub(crate) fn sps_reorder(nal: &[u8]) -> Option<crate::codec::video::Reorder> {
	let sps = Sps::parse(nal).ok()?;
	Some(crate::codec::video::Reorder {
		depth: sps.reorder_depth(),
		period: sps.period(),
	})
}

/// The HRD an SPS NAL unit's VUI declares at its highest sub-layer, when it carries one: the
/// NAL HRD's last schedule, or the VCL HRD's when that is all there is.
pub(crate) fn sps_hrd(nal: &[u8]) -> Option<crate::codec::video::Hrd> {
	Sps::parse(nal).ok()?.hrd()
}

/// Annex-B → length-prefixed transmuxer; the H.265 analogue of
/// [`crate::codec::h264::Avc1`].
///
/// The active VPS/SPS/PPS set is scoped to the latest keyframe: a frame that
/// carries parameter sets redefines those of each layer it carries them for, so
/// a mid-stream reconfiguration drops the superseded ones instead of
/// accumulating them forever.
pub struct Hvc1 {
	hvcc: Option<Bytes>,
	/// The active VPS NALs (from the most recent keyframe that carried them).
	vps: ParameterSets,
	/// The active SPS NALs.
	sps: ParameterSets,
	/// The active PPS NALs.
	pps: ParameterSets,
}

impl Default for Hvc1 {
	fn default() -> Self {
		Self::new()
	}
}

impl Hvc1 {
	/// Build a new transform for a hev1 source.
	pub fn new() -> Self {
		Self {
			hvcc: None,
			vps: ParameterSets::new(),
			sps: ParameterSets::new(),
			pps: ParameterSets::new(),
		}
	}

	/// The HEVCDecoderConfigurationRecord, available once VPS+SPS+PPS have been observed.
	pub fn hvcc(&self) -> Option<&Bytes> {
		self.hvcc.as_ref()
	}

	/// Convert one decoded frame's payload to the hvc1 wire shape.
	///
	/// Returns:
	/// - `Ok(Some(payload))` if a length-prefixed sample is ready to emit.
	/// - `Ok(None)` if the input contained only parameter sets and the
	///   transform is still waiting for slice NALs (hvcC may have been
	///   built as a side effect).
	pub fn transform(&mut self, payload: Bytes) -> Result<Option<Bytes>> {
		let mut buf = payload.clone();
		let mut nal_iter = crate::codec::annexb::NalIterator::new(&mut buf);

		let mut out = BytesMut::with_capacity(payload.remaining());
		let mut frame_vps = ParameterSets::new();
		let mut frame_sps = ParameterSets::new();
		let mut frame_pps = ParameterSets::new();
		let mut emitted_any_slice = false;

		loop {
			let nal = match nal_iter.next() {
				Some(Ok(n)) => n,
				Some(Err(e)) => return Err(e.into()),
				None => break,
			};
			if process_nal(&nal, &mut out, &mut frame_vps, &mut frame_sps, &mut frame_pps)? {
				emitted_any_slice = true;
			}
		}

		if let Some(nal) = nal_iter.flush()?
			&& process_nal(&nal, &mut out, &mut frame_vps, &mut frame_sps, &mut frame_pps)?
		{
			emitted_any_slice = true;
		}

		// A frame that carries parameter sets (a keyframe) redefines the active
		// set; adopt it so a superseded configuration's VPS/SPS/PPS are dropped
		// rather than lingering in the hvcC. Per type and layer, so a frame that
		// updates only one kind or layer keeps the others.
		let mut changed = false;
		for (active, frame) in [
			(&mut self.vps, frame_vps),
			(&mut self.sps, frame_sps),
			(&mut self.pps, frame_pps),
		] {
			changed |= crate::codec::annexb::adopt_parameter_sets(active, frame);
		}
		if changed {
			self.rebuild_hvcc()?;
		}

		if !emitted_any_slice {
			return Ok(None);
		}

		Ok(Some(out.freeze()))
	}

	fn rebuild_hvcc(&mut self) -> Result<()> {
		if self.vps.is_empty() || self.sps.is_empty() || self.pps.is_empty() {
			return Ok(());
		}
		let [vps, sps, pps] = [&self.vps, &self.sps, &self.pps].map(|sets| sets.values().cloned().collect::<Vec<_>>());
		self.hvcc = Some(build_hvcc(&vps, &sps, &pps)?);
		Ok(())
	}
}

/// Process one NAL: VPS/SPS/PPS are collected by id into this frame's
/// sets, everything else is length-prefixed and appended to `out`. Returns true
/// if the NAL was a slice (i.e. produced sample bytes).
fn process_nal(
	nal: &Bytes,
	out: &mut BytesMut,
	frame_vps: &mut ParameterSets,
	frame_sps: &mut ParameterSets,
	frame_pps: &mut ParameterSets,
) -> Result<bool> {
	if nal.is_empty() {
		return Ok(false);
	}
	// HEVC NAL header is 2 bytes; type is bits 1..=6 of byte 0.
	match NalType::of(nal[0]) {
		NalType::VPS => {
			InBandCodec::H265.insert_parameter_set(frame_vps, nal)?;
			Ok(false)
		}
		NalType::SPS => {
			InBandCodec::H265.insert_parameter_set(frame_sps, nal)?;
			Ok(false)
		}
		NalType::PPS => {
			InBandCodec::H265.insert_parameter_set(frame_pps, nal)?;
			Ok(false)
		}
		_ => {
			let len = u32::try_from(nal.len()).map_err(|_| Error::NalTooLarge)?;
			out.extend_from_slice(&len.to_be_bytes());
			out.extend_from_slice(nal);
			Ok(true)
		}
	}
}

/// Build an HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 §8.3.3).
/// Each NAL array (VPS, SPS, PPS) carries every distinct parameter set the
/// stream defined, in the order given; the profile/tier fields are read from
/// the first base-layer SPS.
pub(crate) fn build_hvcc(vps_nals: &[Bytes], sps_nals: &[Bytes], pps_nals: &[Bytes]) -> Result<Bytes> {
	let first_sps = base_sps(sps_nals)?.ok_or(Error::MissingSps)?;
	// mp4-atom truncates the counts and lengths rather than refusing them.
	for (label, nals) in [("VPS", vps_nals), ("SPS", sps_nals), ("PPS", pps_nals)] {
		if nals.len() > u16::MAX as usize {
			return Err(Error::TooManyNals(label, nals.len()));
		}
		for nal in nals {
			if nal.len() > u16::MAX as usize {
				return Err(Error::NalTooLargeForHvcc(label, nal.len()));
			}
		}
	}

	let parsed = Sps::parse_or_head(first_sps)?;
	let sps = &parsed.sps;
	let arrays = [
		(NalType::VPS, vps_nals),
		(NalType::SPS, sps_nals),
		(NalType::PPS, pps_nals),
	]
	.into_iter()
	.map(|(nal_type, nals)| mp4_atom::HvcCArray {
		completeness: true,
		nal_unit_type: nal_type.0,
		nalus: nals.iter().map(|nal| nal.to_vec()).collect(),
	})
	.collect();

	Ok(encode_hvcc(&mp4_atom::Hvcc {
		configuration_version: 1,
		general_profile_space: sps.profile_tier_level.general.profile_space,
		general_tier_flag: sps.profile_tier_level.general.tier_flag,
		general_profile_idc: sps.profile_tier_level.general.profile_idc,
		general_profile_compatibility_flags: parsed.profile_compatibility_flags(),
		general_constraint_indicator_flags: parsed.constraint_flags(),
		general_level_idc: sps.profile_tier_level.general_level_idc,
		min_spatial_segmentation_idc: 0, // unknown
		parallelism_type: 0,             // mixed
		chroma_format_idc: sps.chroma_format_idc,
		bit_depth_luma_minus8: sps.bit_depth_luma_minus8,
		bit_depth_chroma_minus8: sps.bit_depth_chroma_minus8,
		avg_frame_rate: 0, // unspecified
		constant_frame_rate: 0,
		num_temporal_layers: sps.max_sub_layers_minus1 + 1,
		temporal_id_nested: sps.temporal_id_nesting_flag,
		length_size_minus_one: 3,
		arrays,
	}))
}

/// An hvcC whose parameter sets will arrive in the samples, from a catalog codec
/// string that already fixes the record.
///
/// Main and Main Still Picture are 8-bit 4:2:0. Main 10's depth is 8 or 10, and
/// any other profile or profile space is not fixed by the codec string.
pub(crate) fn catalog_hvcc(h265: &hang::catalog::H265) -> Option<Bytes> {
	if !h265.in_band || h265.profile_space != 0 || !matches!(h265.profile_idc, 1 | 3) {
		return None;
	}

	Some(encode_hvcc(&mp4_atom::Hvcc {
		configuration_version: 1,
		general_profile_space: h265.profile_space,
		general_tier_flag: h265.tier == hang::catalog::Tier::High,
		general_profile_idc: h265.profile_idc,
		general_profile_compatibility_flags: h265.profile_compatibility_flags,
		general_constraint_indicator_flags: h265.constraint_flags,
		general_level_idc: h265.level_idc,
		chroma_format_idc: 1, // 4:2:0
		// numTemporalLayers 0 leaves temporalIdNested ignored.
		length_size_minus_one: 3,
		..Default::default()
	}))
}

/// Encode a record whose counts and lengths the caller has already bounded.
fn encode_hvcc(record: &mp4_atom::Hvcc) -> Bytes {
	use mp4_atom::Atom;
	let mut out = BytesMut::new();
	record
		.encode_body(&mut out)
		.expect("mp4-atom masks every hvcC field to its width");
	out.freeze()
}

/// Extract the parameter-set NALs (VPS, SPS, PPS in array order) and the NALU
/// length size from an HEVCDecoderConfigurationRecord. The inverse of
/// [`build_hvcc`]; used to re-emit out-of-band hvc1 parameter sets as inline
/// Annex-B (e.g. for MPEG-TS).
pub(crate) fn hvcc_params(hvcc: &[u8]) -> Result<(usize, Vec<Bytes>)> {
	let record = decode_hvcc(hvcc)?;
	let params = record
		.arrays
		.into_iter()
		.flat_map(|array| array.nalus)
		.map(Bytes::from)
		.collect();
	Ok((usize::from(record.length_size_minus_one) + 1, params))
}

/// Decode an HEVCDecoderConfigurationRecord body with mp4-atom.
fn decode_hvcc(hvcc: &[u8]) -> Result<mp4_atom::Hvcc> {
	use mp4_atom::Atom;
	if hvcc.len() < 23 {
		return Err(Error::HvccTooShort);
	}
	mp4_atom::Hvcc::decode_body(&mut &hvcc[..]).map_err(|_| Error::HvccTruncated)
}

/// Real parameter sets, mostly from a single-frame x265 encode (1280x720, Main profile),
/// for tests that need an SPS rather than hand-built bytes, and the fuzz seeds.
#[cfg(any(test, feature = "_fuzz"))]
#[cfg_attr(
	not(test),
	expect(dead_code, reason = "the fuzz seeds use only the Main parameter sets")
)]
pub(crate) mod fixtures {
	use bytes::Bytes;

	pub(crate) const VPS: &[u8] = &[
		0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
		0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
	];
	pub(crate) const SPS: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d,
		0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0, 0x5a, 0x02, 0x00, 0x00, 0x03, 0x00,
		0x02, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x10,
	];
	pub(crate) const PPS: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];

	/// The base-layer SPS from a 128x64 two-view MV-HEVC x265 4.2 encode (`--num-views 2 --format 1`).
	pub(crate) const MV_SPS: &[u8] = &[
		0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9f, 0xa8, 0x00, 0x00, 0x03, 0x00, 0x00, 0x1e, 0xa0,
		0x10, 0x20, 0x41, 0x65, 0xba, 0x92, 0x4c, 0xae, 0x01, 0x00, 0x00, 0x03, 0x03, 0xe8, 0x00, 0x00, 0x61, 0xa8,
		0x14, 0x04,
	];
	/// The same encode's second-view SPS: `nuh_layer_id` 1, `sps_seq_parameter_set_id` 1, and the
	/// multi-layer layout (`sps_ext_or_max_sub_layers_minus1` 7), which the base layout misreads.
	pub(crate) const MV_SPS_LAYER1: &[u8] = &[0x42, 0x09, 0x0e, 0x85, 0x92, 0x4c, 0xae, 0x00, 0x50, 0x30];
	/// The same encode's second-view PPS (`nuh_layer_id` 1, `pps_pic_parameter_set_id` 1).
	pub(crate) const MV_PPS_LAYER1: &[u8] = &[0x44, 0x09, 0x48, 0x57, 0x2b, 0x02, 0x2a, 0x01, 0x40];

	/// SPS from a 64x64 Main 10 x265 encode with `colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc`.
	pub(crate) const SPS_HDR10: &[u8] = &[
		0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e,
		0xa0, 0x20, 0x81, 0x04, 0xd9, 0x65, 0x65, 0x4a, 0x4c, 0x2f, 0x01, 0x6a, 0x12, 0x20, 0x12, 0x08, 0x00, 0x00,
		0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x40,
	];
	/// The same encode's `max-cll=1000,400` prefix SEI.
	pub(crate) const SEI_CONTENT_LIGHT: &[u8] = &[0x4e, 0x01, 0x90, 0x04, 0x03, 0xe8, 0x01, 0x90, 0x80];
	/// The same encode's `master-display` prefix SEI: a 1000-nit BT.2020 display with a D65 white point.
	pub(crate) const SEI_MASTERING: &[u8] = &[
		0x4e, 0x01, 0x89, 0x18, 0x21, 0x34, 0x9b, 0xaa, 0x19, 0x96, 0x08, 0xfc, 0x8a, 0x48, 0x39, 0x08, 0x3d, 0x13,
		0x40, 0x42, 0x00, 0x98, 0x96, 0x80, 0x00, 0x00, 0x03, 0x00, 0x32, 0x80,
	];
	/// SPS from a 64x64, 25 fps x265 encode with `bframes=3:b-pyramid=1` and HRD signalling
	/// (`sps_max_num_reorder_pics` 2).
	pub(crate) const SPS_PYRAMID: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c,
		0xa0, 0x20, 0x81, 0x05, 0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80,
		0x00, 0x00, 0x0c, 0xb0, 0x0a, 0x48, 0x2f, 0x00, 0x07, 0xa1, 0x20, 0x00, 0xf4, 0x24, 0x40,
	];

	/// SPS from a Viewtron IP-PTZ-440 (1920x1080 Main@L5.0, 10 fps). Its VUI sets
	/// `colour_description_present_flag` with `colour_primaries`, `transfer_characteristics`
	/// and `matrix_coeffs` all 0 on a 4:2:0 stream. ITU-T H.265 E.3.1 forbids `matrix_coeffs`
	/// 0 there, so the SPS parser keeps only its head; libavcodec and GStreamer accept it.
	pub(crate) const SPS_ZERO_COLOUR: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
		0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x8a, 0xad, 0x3b, 0xa2, 0x4b, 0xb9, 0x08, 0x00, 0x00, 0x03,
		0x00, 0x20, 0x05, 0x26, 0x5c, 0x00, 0x33, 0x7f, 0x98, 0x01,
	];

	/// SPS from a 1280x720, 60 fps hevc_nvenc encode (`p1`, `ull`), the desktop host's shape. Its VUI
	/// sets `aspect_ratio_idc` 1: square samples.
	pub(crate) const SPS_NVENC: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78,
		0xa0, 0x02, 0x80, 0x80, 0x2e, 0x1f, 0x13, 0x96, 0x5d, 0x29, 0x08, 0x46, 0x45, 0xd5, 0x0c, 0x04, 0x04, 0x00,
		0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf1, 0x80, 0x17, 0x79, 0x44, 0x00, 0x02, 0xdc, 0x6c, 0x00,
		0x00, 0x2d, 0xc6, 0xc0, 0x40,
	];

	/// SPS from a 1440x1080 hevc_nvenc encode with 4:3 samples (`setsar=4/3`), shown 16:9.
	pub(crate) const SPS_ANAMORPHIC: &[u8] = &[
		0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78,
		0xa0, 0x02, 0xd0, 0x80, 0x11, 0x07, 0xcb, 0x96, 0x5d, 0x29, 0x08, 0x46, 0x45, 0xd5, 0x0c, 0x38, 0x04, 0x00,
		0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x79, 0x80, 0x17, 0x79, 0x44, 0x00, 0x02, 0xdc, 0x6c, 0x00,
		0x00, 0xf4, 0x24, 0x04,
	];

	/// An hvcC record built from the real parameter sets (4-byte NALU lengths).
	pub(crate) fn hvcc() -> Bytes {
		super::build_hvcc(
			&[Bytes::from_static(VPS)],
			&[Bytes::from_static(SPS)],
			&[Bytes::from_static(PPS)],
		)
		.expect("real parameter sets must build an hvcC")
	}
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;
	use bytes::BufMut;

	/// Length-prefix each NAL with a 4-byte big-endian length, the hvc1 wire shape.
	fn length_prefixed(nals: &[&[u8]]) -> Vec<u8> {
		let mut au = Vec::new();
		for nal in nals {
			au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			au.extend_from_slice(nal);
		}
		au
	}

	fn ts() -> moq_net::Timestamp {
		moq_net::Timestamp::from_micros(0).unwrap()
	}

	#[test]
	fn sps_reorder_reads_the_highest_sub_layer() {
		let reorder = sps_reorder(fixtures::SPS_PYRAMID).unwrap();
		assert_eq!(reorder.depth, 2);
		assert_eq!(reorder.period, Some((1, 25)));
		assert_eq!(sps_reorder(&fixtures::SPS[..8]), None);
	}

	/// A keyframe redefining only an enhancement layer's sets keeps the base layer's in the hvcC.
	#[test]
	fn hvc1_keeps_the_base_layer_beside_an_enhancement_update() {
		let annexb = |nals: &[&[u8]]| {
			let mut buf = BytesMut::new();
			for nal in nals {
				buf.extend_from_slice(&[0, 0, 0, 1]);
				buf.extend_from_slice(nal);
			}
			buf.freeze()
		};
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa];
		let mut hvc1 = Hvc1::new();
		hvc1.transform(annexb(&[fixtures::VPS, fixtures::MV_SPS, fixtures::PPS, idr]))
			.unwrap();
		hvc1.transform(annexb(&[fixtures::MV_SPS_LAYER1, fixtures::MV_PPS_LAYER1, idr]))
			.unwrap();
		let params = Hvcc::parse(hvc1.hvcc().unwrap()).unwrap();
		assert_eq!(params.sps, [fixtures::MV_SPS, fixtures::MV_SPS_LAYER1]);
		assert_eq!(params.pps, [fixtures::PPS, fixtures::MV_PPS_LAYER1]);
	}

	/// hvc1: a length-prefixed access unit with an IDR slice wraps as one keyframe;
	/// the payload is passed through verbatim. The leading prefix-SEI NAL exercises
	/// the walk past non-slice NALs.
	#[test]
	fn hvc1_frame_keyframe() {
		let sei: &[u8] = &[0x4e, 0x01, 0x05, 0xff]; // PrefixSeiNut (39)
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let au = length_prefixed(&[sei, idr]);

		let frame = hvc1_frame(&au, 4, ts()).unwrap();
		assert!(frame.keyframe);
		assert_eq!(frame.payload, au);
	}

	/// hvc1: CRA opens a group too; HEVC random access is broader than IDR.
	#[test]
	fn hvc1_frame_cra_keyframe() {
		let cra: &[u8] = &[0x2a, 0x01, 0x80, 0x55]; // CraNut (21)
		let au = length_prefixed(&[cra]);

		let frame = hvc1_frame(&au, 4, ts()).unwrap();
		assert!(frame.keyframe);
	}

	/// hvc1: a trailing delta slice is not a keyframe.
	#[test]
	fn hvc1_frame_delta() {
		let trail: &[u8] = &[0x02, 0x01, 0x80, 0x33]; // TrailR (1)
		let au = length_prefixed(&[trail]);

		let frame = hvc1_frame(&au, 4, ts()).unwrap();
		assert!(!frame.keyframe);
	}

	/// hvc1: a NAL header whose low five bits read as an H.264 IDR (0x05) is a
	/// TsaN delta slice under the 2-byte HEVC header and must not be flagged a
	/// keyframe.
	#[test]
	fn hvc1_frame_tsa_delta_not_h264_idr() {
		let tsa: &[u8] = &[0x05, 0x01, 0x80, 0x33]; // TsaN (2)
		let au = length_prefixed(&[tsa]);

		let frame = hvc1_frame(&au, 4, ts()).unwrap();
		assert!(!frame.keyframe);
	}

	/// The real-SPS fixture resolves a full out-of-band config: dimensions from
	/// the parsed SPS and the hvcC itself as the catalog `description`.
	/// The hvcC's SPS signals the colour; a refused SPS signals none rather than failing.
	#[test]
	fn hvcc_config_reads_the_sps_colour() {
		let hvcc = |sps: &'static [u8]| {
			build_hvcc(
				&[Bytes::from_static(fixtures::VPS)],
				&[Bytes::from_static(sps)],
				&[Bytes::from_static(fixtures::PPS)],
			)
			.unwrap()
		};
		let color = config_from_hvcc(&hvcc(fixtures::SPS_HDR10)).unwrap().color.unwrap();
		assert_eq!(
			(color.primaries, color.transfer, color.matrix, color.range),
			(Some(9), Some(16), Some(9), Some(hang::catalog::ColorRange::Limited))
		);
		assert_eq!(config_from_hvcc(&hvcc(fixtures::SPS)).unwrap().color, None);
		assert_eq!(config_from_hvcc(&hvcc(fixtures::SPS_ZERO_COLOUR)).unwrap().color, None);
	}

	#[test]
	fn config_from_hvcc_resolves_real_sps() {
		let hvcc = fixtures::hvcc();
		let config = config_from_hvcc(&hvcc).unwrap();

		let hang::catalog::VideoCodec::H265(h265) = &config.codec else {
			panic!("expected H.265 codec")
		};
		assert!(!h265.in_band, "hvcC config is out-of-band");
		assert_eq!(config.coded_width, Some(1280));
		assert_eq!(config.coded_height, Some(720));
		assert_eq!(config.description.as_deref(), Some(hvcc.as_ref()));
	}

	/// Hand-build an hvcC (the layout `build_hvcc` emits) and assert the
	/// parameter sets and length size are recovered. Built by hand rather than
	/// via `build_hvcc` so it doesn't need a real, parseable HEVC SPS.
	#[test]
	fn hvcc_params_parses_vps_sps_pps() {
		let vps = &[0x40, 0x01, 0x0c][..]; // NAL type 32
		let sps = &[0x42, 0x01, 0x01, 0x60][..]; // NAL type 33
		let pps = &[0x44, 0x01, 0xc0][..]; // NAL type 34

		let mut hvcc = BytesMut::new();
		hvcc.extend_from_slice(&[0u8; 21]); // fixed fields up to (but not including) byte 21
		hvcc.put_u8(0xfc | 0x03); // byte 21: ...| lengthSizeMinusOne = 3 -> length_size 4
		hvcc.put_u8(3); // numOfArrays
		for (nal_type, nal) in [(NalType::VPS.0, vps), (NalType::SPS.0, sps), (NalType::PPS.0, pps)] {
			hvcc.put_u8(0x80 | (nal_type & 0x3f));
			hvcc.put_u16(1); // numNalus
			hvcc.put_u16(nal.len() as u16);
			hvcc.put_slice(nal);
		}

		let (length_size, params) = hvcc_params(&hvcc).unwrap();
		assert_eq!(length_size, 4);
		assert_eq!(params.len(), 3);
		assert_eq!(params[0].as_ref(), vps);
		assert_eq!(params[1].as_ref(), sps);
		assert_eq!(params[2].as_ref(), pps);
	}

	/// hev1: an inline SPS whose VUI carries zeroed colour fields on 4:2:0 still configures the
	/// rendition from the fields before the VUI.
	#[test]
	fn hev1_config_tolerates_zeroed_colour_description() {
		let mut annexb = Vec::new();
		for nal in [fixtures::VPS, fixtures::SPS_ZERO_COLOUR, fixtures::PPS] {
			annexb.extend_from_slice(&[0, 0, 0, 1]);
			annexb.extend_from_slice(nal);
		}
		let config = config(&annexb).expect("the SPS head is well-formed");
		let hang::catalog::VideoCodec::H265(h265) = &config.codec else {
			panic!("expected H.265 codec")
		};
		assert!(h265.in_band);
		assert_eq!(h265.to_string(), "hev1.1.6.L150");
		assert_eq!((config.coded_width, config.coded_height), (Some(1920), Some(1080)));
	}

	/// hvc1: the same SPS builds an hvcC and resolves an out-of-band config. The record header
	/// matches, byte for byte, the one GStreamer's h265parse builds from this SPS.
	#[test]
	fn hvcc_tolerates_zeroed_colour_description() {
		let hvcc = build_hvcc(
			&[Bytes::from_static(fixtures::VPS)],
			&[Bytes::from_static(fixtures::SPS_ZERO_COLOUR)],
			&[Bytes::from_static(fixtures::PPS)],
		)
		.expect("the SPS head is well-formed");
		assert_eq!(
			&hvcc[..23],
			&[
				0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x96, 0xf0, 0x00, 0xfc, 0xfd,
				0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x03,
			]
		);
		let config = config_from_hvcc(&hvcc).unwrap();
		assert_eq!((config.coded_width, config.coded_height), (Some(1920), Some(1080)));
	}

	/// The SPS and catalog paths keep `profile_compatibility_flags` as raw
	/// big-endian bytes, including across codec-string formatting and parsing.
	#[test]
	fn bitstream_and_catalog_paths_agree() {
		use std::str::FromStr;

		let config = config_from_hvcc(&fixtures::hvcc()).unwrap();
		let hang::catalog::VideoCodec::H265(h265) = &config.codec else {
			panic!("expected H.265 codec")
		};

		// x265 Main profile: general_profile_compatibility_flag[1] and [2] set.
		assert_eq!(h265.profile_compatibility_flags, [0x60, 0, 0, 0]);

		let encoded = h265.to_string();
		assert_eq!(encoded, "hvc1.1.6.L93.90");

		let parsed = hang::catalog::H265::from_str(&encoded).unwrap();
		assert_eq!(parsed.profile_compatibility_flags, h265.profile_compatibility_flags);
	}

	fn hevc(profile_idc: u8, in_band: bool, profile_space: u8) -> hang::catalog::H265 {
		hang::catalog::H265 {
			in_band,
			profile_space,
			profile_idc,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		}
	}

	fn decode_hvcc(bytes: &Bytes) -> mp4_atom::Hvcc {
		use mp4_atom::Atom;
		mp4_atom::Hvcc::decode_body(&mut std::io::Cursor::new(bytes.as_ref())).unwrap()
	}

	#[test]
	fn catalog_hvcc_main_and_still_picture_round_trip() {
		for profile_idc in [1, 3] {
			let hvcc = decode_hvcc(&catalog_hvcc(&hevc(profile_idc, true, 0)).unwrap());
			assert_eq!(hvcc.general_profile_idc, profile_idc);
			assert_eq!(hvcc.general_profile_space, 0);
			assert!(!hvcc.general_tier_flag);
			assert_eq!(hvcc.general_profile_compatibility_flags, [0x60, 0, 0, 0]);
			assert_eq!(hvcc.general_constraint_indicator_flags, [0x90, 0, 0, 0, 0, 0]);
			assert_eq!(hvcc.general_level_idc, 93);
			assert_eq!(hvcc.chroma_format_idc, 1);
			assert_eq!(hvcc.bit_depth_luma_minus8, 0);
			assert_eq!(hvcc.bit_depth_chroma_minus8, 0);
			assert_eq!(hvcc.length_size_minus_one, 3);
			assert_eq!(hvcc.num_temporal_layers, 0);
			assert!(!hvcc.temporal_id_nested);
			assert!(hvcc.arrays.is_empty());
		}
	}

	#[test]
	fn catalog_hvcc_refuses_profiles_the_string_cannot_describe() {
		assert!(catalog_hvcc(&hevc(2, true, 0)).is_none(), "Main 10");
		assert!(catalog_hvcc(&hevc(1, true, 1)).is_none(), "profile space");
		assert!(catalog_hvcc(&hevc(1, false, 0)).is_none(), "out of band");
	}

	/// An hvcC listing an SPS for each view, the enhancement layer's first: the catalog reads the
	/// base layer's, an hvcC listing only the enhancement layer's is refused, and one listing no
	/// SPS leaves the config to the in-band SPS.
	#[test]
	fn hvcc_reads_only_the_base_layer_sps() {
		let layered = build_hvcc(
			&[Bytes::from_static(fixtures::VPS)],
			&[
				Bytes::from_static(fixtures::MV_SPS_LAYER1),
				Bytes::from_static(fixtures::MV_SPS),
			],
			&[Bytes::from_static(fixtures::PPS)],
		)
		.unwrap();
		let config = config_from_hvcc(&layered).unwrap();
		assert_eq!((config.coded_width, config.coded_height), (Some(128), Some(64)));
		let mut applied = config.clone();
		applied.reorder = Some(9);
		apply_hvcc_sps(&decode_hvcc(&layered), &mut applied).unwrap();
		assert_eq!(applied.reorder, config.reorder);

		let mut record = decode_hvcc(&layered);
		let with_sps = |record: &mp4_atom::Hvcc, sps: Vec<Vec<u8>>| {
			let mut record = record.clone();
			for array in &mut record.arrays {
				if NalType(array.nal_unit_type) == NalType::SPS {
					array.nalus = sps.clone();
				}
			}
			record
		};
		let enhancement = with_sps(&record, vec![fixtures::MV_SPS_LAYER1.to_vec()]);
		assert!(matches!(
			config_from_hvcc(&encode_hvcc(&enhancement)),
			Err(Error::NoBaseLayerSps)
		));
		assert!(matches!(
			apply_hvcc_sps(&enhancement, &mut config.clone()),
			Err(Error::NoBaseLayerSps)
		));
		assert!(matches!(
			build_hvcc(
				&[Bytes::from_static(fixtures::VPS)],
				&[Bytes::from_static(fixtures::MV_SPS_LAYER1)],
				&[Bytes::from_static(fixtures::PPS)],
			),
			Err(Error::NoBaseLayerSps)
		));

		record
			.arrays
			.retain(|array| NalType(array.nal_unit_type) != NalType::SPS);
		let mut untouched = config.clone();
		apply_hvcc_sps(&record, &mut untouched).unwrap();
		assert_eq!(untouched, config);
	}
}

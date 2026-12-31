use ash::vk::{self, native::*};

use crate::encode::{Codec, Config};
use crate::{Error, color::Range};

use super::session::{Picture, Session};

pub(super) const H264: StdVideoH264ProfileIdc = StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN;
pub(super) const H265: StdVideoH265ProfileIdc = StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN;

// ash's native Standard Video bindings contain only C integers, bitfields,
// arrays and nullable raw pointers. Zero fills their reserved and absent fields.
macro_rules! std_video {
	($ty:ident { $($field:ident: $value:expr),* $(,)? }) => {
		$ty {
			$($field: $value,)*
			// SAFETY: this macro is only used with native Standard Video C structs.
			..unsafe { std::mem::zeroed::<$ty>() }
		}
	};
}

pub(super) fn profile<T>(codec: Codec, with: impl FnOnce(&vk::VideoProfileInfoKHR<'_>) -> T) -> T {
	let mut usage = vk::VideoEncodeUsageInfoKHR::default()
		.video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
		.tuning_mode(vk::VideoEncodeTuningModeKHR::LOW_LATENCY);
	let base = vk::VideoProfileInfoKHR::default()
		.video_codec_operation(operation(codec))
		.chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
		.luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
		.chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
		.push_next(&mut usage);
	match codec {
		Codec::H264 => with(&base.push_next(&mut vk::VideoEncodeH264ProfileInfoKHR::default().std_profile_idc(H264))),
		Codec::H265 => with(&base.push_next(&mut vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(H265))),
		Codec::Av1 => unreachable!("refused at open"),
	}
}

pub(super) fn operation(codec: Codec) -> vk::VideoCodecOperationFlagsKHR {
	match codec {
		Codec::H264 => vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
		Codec::H265 => vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
		Codec::Av1 => unreachable!("refused at open"),
	}
}

pub(super) enum Limits {
	H264(vk::VideoEncodeH264CapabilitiesKHR<'static>),
	H265(vk::VideoEncodeH265CapabilitiesKHR<'static>),
}

impl Limits {
	pub(super) fn new(codec: Codec) -> Self {
		match codec {
			Codec::H264 => Self::H264(Default::default()),
			Codec::H265 => Self::H265(Default::default()),
			Codec::Av1 => unreachable!("refused at open"),
		}
	}

	pub(super) fn chain<'a>(&'a mut self, caps: vk::VideoCapabilitiesKHR<'a>) -> vk::VideoCapabilitiesKHR<'a> {
		match self {
			Self::H264(codec) => caps.push_next(codec),
			Self::H265(codec) => caps.push_next(codec),
		}
	}

	pub(super) fn limits(&self) -> (i32, i32, u32, bool) {
		match self {
			Self::H264(caps) => (
				caps.min_qp,
				caps.max_qp,
				caps.max_p_picture_l0_reference_count,
				caps.requires_gop_remaining_frames != 0,
			),
			Self::H265(caps) => (
				caps.min_qp,
				caps.max_qp,
				caps.max_p_picture_l0_reference_count,
				caps.requires_gop_remaining_frames != 0,
			),
		}
	}

	pub(super) fn parameters(&self, session: &mut Session, config: &Config) -> Result<(), Error> {
		let color = config.resolved_color();
		let codes = color.code_points();
		let coded = session.coded;
		let crop = ((coded.width - config.width) / 2, (coded.height - config.height) / 2);
		let base = vk::VideoSessionParametersCreateInfoKHR::default().video_session(session.raw);
		match self {
			Self::H264(caps) => {
				let (level, max_bitrate) = Level::h264(coded, config, caps.max_level_idc)?;
				session.max_bitrate = session.max_bitrate.min(max_bitrate);
				let mut vui = std_video!(StdVideoH264SequenceParameterSetVui {
					video_format: 5,
					colour_primaries: codes.primaries,
					transfer_characteristics: codes.transfer,
					matrix_coefficients: codes.matrix,
					max_dec_frame_buffering: 1,
				});
				vui.flags.set_video_signal_type_present_flag(1);
				vui.flags
					.set_video_full_range_flag(u32::from(color.range == Range::Full));
				vui.flags.set_color_description_present_flag(1);
				vui.flags.set_bitstream_restriction_flag(1);
				let mut sps = std_video!(StdVideoH264SequenceParameterSet {
					profile_idc: H264,
					level_idc: level,
					chroma_format_idc: StdVideoH264ChromaFormatIdc_STD_VIDEO_H264_CHROMA_FORMAT_IDC_420,
					pic_order_cnt_type: StdVideoH264PocType_STD_VIDEO_H264_POC_TYPE_0,
					log2_max_frame_num_minus4: 12,
					log2_max_pic_order_cnt_lsb_minus4: 12,
					max_num_ref_frames: 1,
					pic_width_in_mbs_minus1: coded.width / 16 - 1,
					pic_height_in_map_units_minus1: coded.height / 16 - 1,
					frame_crop_right_offset: crop.0,
					frame_crop_bottom_offset: crop.1,
					pSequenceParameterSetVui: &vui,
				});
				sps.flags.set_frame_mbs_only_flag(1);
				sps.flags.set_direct_8x8_inference_flag(1);
				sps.flags.set_frame_cropping_flag(u32::from(crop != (0, 0)));
				sps.flags.set_vui_parameters_present_flag(1);
				let mut pps = std_video!(StdVideoH264PictureParameterSet {});
				pps.flags.set_entropy_coding_mode_flag(1);
				pps.flags.set_deblocking_filter_control_present_flag(1);
				let add = vk::VideoEncodeH264SessionParametersAddInfoKHR::default()
					.std_sp_ss(std::slice::from_ref(&sps))
					.std_pp_ss(std::slice::from_ref(&pps));
				let mut create = vk::VideoEncodeH264SessionParametersCreateInfoKHR::default()
					.max_std_sps_count(1)
					.max_std_pps_count(1)
					.parameters_add_info(&add);
				let mut get = vk::VideoEncodeH264SessionParametersGetInfoKHR::default()
					.write_std_sps(true)
					.write_std_pps(true);
				session.parameters(
					&base.push_next(&mut create),
					&vk::VideoEncodeSessionParametersGetInfoKHR::default().push_next(&mut get),
				)
			}
			Self::H265(caps) => {
				let (level, max_bitrate) = Level::h265(coded, config, caps.max_level_idc)?;
				session.max_bitrate = session.max_bitrate.min(max_bitrate);
				let mut profile = std_video!(StdVideoH265ProfileTierLevel {
					general_profile_idc: H265,
					general_level_idc: level
				});
				profile.flags.set_general_progressive_source_flag(1);
				profile.flags.set_general_frame_only_constraint_flag(1);
				let dpb = std_video!(StdVideoH265DecPicBufMgr {
					max_dec_pic_buffering_minus1: [1; 7]
				});
				let mut vps = std_video!(StdVideoH265VideoParameterSet {
					pProfileTierLevel: &profile,
					pDecPicBufMgr: &dpb
				});
				vps.flags.set_vps_temporal_id_nesting_flag(1);
				let mut vui = std_video!(StdVideoH265SequenceParameterSetVui {
					video_format: 5,
					colour_primaries: codes.primaries,
					transfer_characteristics: codes.transfer,
					matrix_coeffs: codes.matrix,
				});
				vui.flags.set_video_signal_type_present_flag(1);
				vui.flags
					.set_video_full_range_flag(u32::from(color.range == Range::Full));
				vui.flags.set_colour_description_present_flag(1);
				let mut sps = std_video!(StdVideoH265SequenceParameterSet {
					chroma_format_idc: StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420,
					pic_width_in_luma_samples: coded.width,
					pic_height_in_luma_samples: coded.height,
					log2_max_pic_order_cnt_lsb_minus4: 12,
					log2_diff_max_min_luma_coding_block_size: 3,
					log2_diff_max_min_luma_transform_block_size: 3,
					// Vulkan KHR exposes no transform-depth capability query. RADV echoes this SPS
					// while coding P pictures at inter depth 3 and intra depth 2, verified here.
					max_transform_hierarchy_depth_inter: 3,
					max_transform_hierarchy_depth_intra: 2,
					conf_win_right_offset: crop.0,
					conf_win_bottom_offset: crop.1,
					pProfileTierLevel: &profile,
					pDecPicBufMgr: &dpb,
					pSequenceParameterSetVui: &vui,
				});
				sps.flags.set_sps_temporal_id_nesting_flag(1);
				sps.flags.set_conformance_window_flag(u32::from(crop != (0, 0)));
				sps.flags.set_vui_parameters_present_flag(1);
				let mut pps = std_video!(StdVideoH265PictureParameterSet {});
				pps.flags.set_cu_qp_delta_enabled_flag(1);
				let add = vk::VideoEncodeH265SessionParametersAddInfoKHR::default()
					.std_vp_ss(std::slice::from_ref(&vps))
					.std_sp_ss(std::slice::from_ref(&sps))
					.std_pp_ss(std::slice::from_ref(&pps));
				let mut create = vk::VideoEncodeH265SessionParametersCreateInfoKHR::default()
					.max_std_vps_count(1)
					.max_std_sps_count(1)
					.max_std_pps_count(1)
					.parameters_add_info(&add);
				let mut get = vk::VideoEncodeH265SessionParametersGetInfoKHR::default()
					.write_std_vps(true)
					.write_std_sps(true)
					.write_std_pps(true);
				session.parameters(
					&base.push_next(&mut create),
					&vk::VideoEncodeSessionParametersGetInfoKHR::default().push_next(&mut get),
				)
			}
		}
	}
}

/// What a stream needs from its level: the larger coded dimension, the picture
/// size and rate, and the bitrate, in the codec's own units.
struct Level([u64; 4]);

/// H.264 Table A-1 (Main profile) in Standard Video enum order: the largest
/// dimension in macroblocks (sqrt(8 * MaxFS)), MaxFS, MaxMBPS, and MaxBR.
const H264_LEVELS: [[u64; 4]; 19] = [
	[28, 99, 1_485, 64_000],
	[56, 396, 3_000, 192_000],
	[56, 396, 6_000, 384_000],
	[56, 396, 11_880, 768_000],
	[56, 396, 11_880, 2_000_000],
	[79, 792, 19_800, 4_000_000],
	[113, 1_620, 20_250, 4_000_000],
	[113, 1_620, 40_500, 10_000_000],
	[169, 3_600, 108_000, 14_000_000],
	[202, 5_120, 216_000, 20_000_000],
	[256, 8_192, 245_760, 20_000_000],
	[256, 8_192, 245_760, 50_000_000],
	[263, 8_704, 522_240, 50_000_000],
	[420, 22_080, 589_824, 135_000_000],
	[543, 36_864, 983_040, 240_000_000],
	[543, 36_864, 2_073_600, 240_000_000],
	[1_055, 139_264, 4_177_920, 240_000_000],
	[1_055, 139_264, 8_355_840, 480_000_000],
	[1_055, 139_264, 16_711_680, 800_000_000],
];

/// H.265 Table A.8 (Main tier) in Standard Video enum order: the largest
/// dimension in luma samples (sqrt(8 * MaxLumaPs)), MaxLumaPs, MaxLumaSr, and
/// MaxBR.
const H265_LEVELS: [[u64; 4]; 13] = [
	[543, 36_864, 552_960, 128_000],
	[991, 122_880, 3_686_400, 1_500_000],
	[1_402, 245_760, 7_372_800, 3_000_000],
	[2_103, 552_960, 16_588_800, 6_000_000],
	[2_804, 983_040, 33_177_600, 10_000_000],
	[4_222, 2_228_224, 66_846_720, 12_000_000],
	[4_222, 2_228_224, 133_693_440, 20_000_000],
	[8_444, 8_912_896, 267_386_880, 25_000_000],
	[8_444, 8_912_896, 534_773_760, 40_000_000],
	[8_444, 8_912_896, 1_069_547_520, 60_000_000],
	[16_888, 35_651_584, 1_069_547_520, 60_000_000],
	[16_888, 35_651_584, 2_139_095_040, 120_000_000],
	[16_888, 35_651_584, 4_278_190_080, 240_000_000],
];

impl Level {
	/// In macroblocks, since the coded size is a whole number of them.
	fn h264(
		coded: vk::Extent2D,
		config: &Config,
		max: StdVideoH264LevelIdc,
	) -> Result<(StdVideoH264LevelIdc, u64), Error> {
		let (width, height) = (u64::from(coded.width / 16), u64::from(coded.height / 16));
		Self::need(width, height, config).lowest(&H264_LEVELS, max)
	}

	fn h265(
		coded: vk::Extent2D,
		config: &Config,
		max: StdVideoH265LevelIdc,
	) -> Result<(StdVideoH265LevelIdc, u64), Error> {
		Self::need(u64::from(coded.width), u64::from(coded.height), config).lowest(&H265_LEVELS, max)
	}

	fn need(width: u64, height: u64, config: &Config) -> Self {
		let size = width * height;
		let rate = (size as f64 * config.framerate.as_f64()).ceil() as u64;
		Self([width.max(height), size, rate, config.resolved_bitrate().as_bps()])
	}

	/// The lowest level covering the stream, up to the device's `max`, and its
	/// bitrate limit, so a small rendition never claims a level its decoders
	/// may refuse. The bitrate is the configured one, which callers set to the
	/// highest they will ask for; the session refuses a raise past the limit.
	fn lowest(&self, levels: &[[u64; 4]], max: u32) -> Result<(u32, u64), Error> {
		levels
			.iter()
			.position(|limits| limits.iter().zip(self.0).all(|(limit, need)| need <= *limit))
			.filter(|&level| level as u32 <= max)
			.map(|level| (level as u32, levels[level][3]))
			.ok_or_else(|| super::unsupported("the stream needs a higher codec level than this device encodes"))
	}
}

#[derive(Clone, Copy)]
pub(super) struct Rate {
	pub(super) bitrate: u64,
	pub(super) fps: crate::FrameRate,
	pub(super) gop: u32,
	pub(super) qp: (i32, i32),
}

impl Rate {
	pub(super) fn control(self, codec: Codec, with: impl FnOnce(&mut vk::VideoEncodeRateControlInfoKHR<'_>)) {
		let layer = vk::VideoEncodeRateControlLayerInfoKHR::default()
			.average_bitrate(self.bitrate)
			.max_bitrate(self.bitrate)
			.frame_rate_numerator(self.fps.numerator())
			.frame_rate_denominator(self.fps.denominator());
		let frame_ms = (1000.0 / self.fps.as_f64()).ceil() as u32;
		let info = vk::VideoEncodeRateControlInfoKHR::default()
			.rate_control_mode(vk::VideoEncodeRateControlModeFlagsKHR::CBR)
			.virtual_buffer_size_in_ms(frame_ms.saturating_mul(3))
			.initial_virtual_buffer_size_in_ms(frame_ms.saturating_mul(2));
		match codec {
			Codec::H264 => {
				let qp = |v| vk::VideoEncodeH264QpKHR::default().qp_i(v).qp_p(v).qp_b(v);
				let mut limits = vk::VideoEncodeH264RateControlLayerInfoKHR::default()
					.use_min_qp(true)
					.min_qp(qp(self.qp.0))
					.use_max_qp(true)
					.max_qp(qp(self.qp.1));
				let layers = [layer.push_next(&mut limits)];
				let mut gop = vk::VideoEncodeH264RateControlInfoKHR::default()
					.flags(
						vk::VideoEncodeH264RateControlFlagsKHR::REGULAR_GOP
							| vk::VideoEncodeH264RateControlFlagsKHR::REFERENCE_PATTERN_FLAT,
					)
					.gop_frame_count(self.gop)
					.idr_period(self.gop)
					.temporal_layer_count(1);
				let mut info = info.layers(&layers);
				// A sibling in the begin and control chains, not an extension of the
				// rate control info, so it is linked by hand. Mutable, because the
				// caller's `push_next` writes its tail.
				info.p_next = std::ptr::from_mut(&mut gop).cast_const().cast();
				with(&mut info);
			}
			Codec::H265 => {
				let qp = |v| vk::VideoEncodeH265QpKHR::default().qp_i(v).qp_p(v).qp_b(v);
				let mut limits = vk::VideoEncodeH265RateControlLayerInfoKHR::default()
					.use_min_qp(true)
					.min_qp(qp(self.qp.0))
					.use_max_qp(true)
					.max_qp(qp(self.qp.1));
				let layers = [layer.push_next(&mut limits)];
				let mut gop = vk::VideoEncodeH265RateControlInfoKHR::default()
					.flags(
						vk::VideoEncodeH265RateControlFlagsKHR::REGULAR_GOP
							| vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT,
					)
					.gop_frame_count(self.gop)
					.idr_period(self.gop)
					.sub_layer_count(1);
				let mut info = info.layers(&layers);
				// A sibling in the begin and control chains, not an extension of the
				// rate control info, so it is linked by hand. Mutable, because the
				// caller's `push_next` writes its tail.
				info.p_next = std::ptr::from_mut(&mut gop).cast_const().cast();
				with(&mut info);
			}
			Codec::Av1 => unreachable!("refused at open"),
		}
	}
}

#[derive(Clone, Copy)]
pub(super) struct Order {
	pub(super) slot: u8,
	pub(super) number: u32,
	pub(super) idr: u16,
}

impl Order {
	fn key(self) -> bool {
		self.number == 0
	}

	fn h264_type(self) -> StdVideoH264PictureType {
		if self.key() {
			StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_IDR
		} else {
			StdVideoH264PictureType_STD_VIDEO_H264_PICTURE_TYPE_P
		}
	}

	fn h265_type(self) -> StdVideoH265PictureType {
		if self.key() {
			StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR
		} else {
			StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P
		}
	}

	fn h264_ref(self) -> StdVideoEncodeH264ReferenceInfo {
		std_video!(StdVideoEncodeH264ReferenceInfo {
			primary_pic_type: self.h264_type(),
			FrameNum: self.number % 65_536,
			PicOrderCnt: (self.number * 2) as i32,
		})
	}

	fn h265_ref(self) -> StdVideoEncodeH265ReferenceInfo {
		std_video!(StdVideoEncodeH265ReferenceInfo {
			pic_type: self.h265_type(),
			PicOrderCntVal: self.number as i32
		})
	}

	pub(super) fn encode(self, previous: Option<Self>, picture: Picture<'_>) {
		match picture.session.codec {
			Codec::H264 => {
				let reference = self.h264_ref();
				let mut setup = vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(&reference);
				let reference = previous.map(Self::h264_ref);
				let mut dpb = reference
					.as_ref()
					.map(|info| vk::VideoEncodeH264DpbSlotInfoKHR::default().std_reference_info(info));
				let mut lists = std_video!(StdVideoEncodeH264ReferenceListsInfo {
					RefPicList0: [0xff; 32],
					RefPicList1: [0xff; 32]
				});
				if let Some(previous) = previous {
					lists.RefPicList0[0] = previous.slot;
				}
				let mut info = std_video!(StdVideoEncodeH264PictureInfo {
					primary_pic_type: self.h264_type(),
					frame_num: self.number % 65_536,
					PicOrderCnt: (self.number * 2) as i32,
					idr_pic_id: self.idr,
					pRefLists: if previous.is_some() { &lists } else { std::ptr::null() },
				});
				info.flags.set_is_reference(1);
				info.flags.set_IdrPicFlag(u32::from(self.key()));
				let header = std_video!(StdVideoEncodeH264SliceHeader {
					slice_type: if self.key() {
						StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_I
					} else {
						StdVideoH264SliceType_STD_VIDEO_H264_SLICE_TYPE_P
					},
					disable_deblocking_filter_idc:
						StdVideoH264DisableDeblockingFilterIdc_STD_VIDEO_H264_DISABLE_DEBLOCKING_FILTER_IDC_DISABLED,
				});
				let slice = vk::VideoEncodeH264NaluSliceInfoKHR::default().std_slice_header(&header);
				let mut codec = vk::VideoEncodeH264PictureInfoKHR::default()
					.std_picture_info(&info)
					.nalu_slice_entries(std::slice::from_ref(&slice));
				picture.encode(self, previous, &mut setup, dpb.as_mut(), &mut codec);
			}
			Codec::H265 => {
				let reference = self.h265_ref();
				let mut setup = vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&reference);
				let reference = previous.map(Self::h265_ref);
				let mut dpb = reference
					.as_ref()
					.map(|info| vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(info));
				let mut lists = std_video!(StdVideoEncodeH265ReferenceListsInfo {
					RefPicList0: [0xff; 15],
					RefPicList1: [0xff; 15]
				});
				if let Some(previous) = previous {
					lists.RefPicList0[0] = previous.slot;
				}
				let rps = std_video!(StdVideoH265ShortTermRefPicSet {
					num_negative_pics: 1,
					used_by_curr_pic_s0_flag: 1
				});
				let mut info = std_video!(StdVideoEncodeH265PictureInfo {
					pic_type: self.h265_type(),
					PicOrderCntVal: self.number as i32,
					pRefLists: if previous.is_some() { &lists } else { std::ptr::null() },
					pShortTermRefPicSet: if previous.is_some() { &rps } else { std::ptr::null() },
				});
				info.flags.set_is_reference(1);
				info.flags.set_pic_output_flag(1);
				info.flags.set_IrapPicFlag(u32::from(self.key()));
				let header = std_video!(StdVideoEncodeH265SliceSegmentHeader {
					slice_type: if self.key() {
						StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_I
					} else {
						StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_P
					},
					MaxNumMergeCand: 5,
				});
				let slice = vk::VideoEncodeH265NaluSliceSegmentInfoKHR::default().std_slice_segment_header(&header);
				let mut codec = vk::VideoEncodeH265PictureInfoKHR::default()
					.std_picture_info(&info)
					.nalu_slice_segment_entries(std::slice::from_ref(&slice));
				picture.encode(self, previous, &mut setup, dpb.as_mut(), &mut codec);
			}
			Codec::Av1 => unreachable!("refused at open"),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::FrameRate;

	fn config(width: u32, height: u32, fps: u32, mbps: Option<u64>) -> Config {
		let mut config = Config::new(width, height, FrameRate::new(fps, 1).unwrap());
		config.bitrate = mbps.map(|mbps| moq_net::bandwidth::Rate::from_bps(mbps * 1_000_000));
		config
	}

	fn coded(width: u32, height: u32) -> vk::Extent2D {
		vk::Extent2D { width, height }
	}

	const H264_MAX: StdVideoH264LevelIdc = StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_2;
	const H265_MAX: StdVideoH265LevelIdc = StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2;

	fn h264(width: u32, height: u32, fps: u32, mbps: Option<u64>) -> Option<(StdVideoH264LevelIdc, u64)> {
		Level::h264(coded(width, height), &config(width, height, fps, mbps), H264_MAX).ok()
	}

	fn h265(width: u32, height: u32, fps: u32, mbps: Option<u64>) -> Option<(StdVideoH265LevelIdc, u64)> {
		Level::h265(coded(width, height), &config(width, height, fps, mbps), H265_MAX).ok()
	}

	/// The answers worked by hand from H.264 Table A-1 and H.265 Table A.8.
	#[test]
	fn the_lowest_level_covers_size_rate_and_bitrate() {
		use StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_0 as H264_3_0;
		use StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_0 as H264_4_0;
		use StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_1 as H264_4_1;
		use StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_2 as H264_4_2;
		use StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_1 as H265_2_1;
		use StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_0 as H265_4_0;
		use StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_1 as H265_4_1;
		use StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0 as H265_5_0;

		assert_eq!(h264(1920, 1088, 30, None), Some((H264_4_0, 20_000_000)));
		assert_eq!(h264(640, 368, 30, None), Some((H264_3_0, 10_000_000)));
		assert_eq!(h264(1920, 1088, 60, None), Some((H264_4_2, 50_000_000)));
		// Bitrate alone raises it: 1080p30 at 30 Mbps exceeds 4.0's 20 Mbps.
		assert_eq!(h264(1920, 1088, 30, Some(30)), Some((H264_4_1, 50_000_000)));
		// So does one long side: 4096x64 is a small frame, but 256 macroblocks
		// wide is past 3.2's 202.
		assert_eq!(h264(4096, 64, 30, None), Some((H264_4_0, 20_000_000)));
		// Nothing covers it.
		assert_eq!(h264(8192, 8192, 120, None), None);

		assert_eq!(h265(1920, 1088, 30, None), Some((H265_4_0, 12_000_000)));
		assert_eq!(h265(640, 368, 30, None), Some((H265_2_1, 3_000_000)));
		assert_eq!(h265(3840, 2160, 30, None), Some((H265_5_0, 25_000_000)));
		assert_eq!(h265(1920, 1088, 30, Some(15)), Some((H265_4_1, 20_000_000)));
	}

	/// A device topping out below what the stream needs refuses it at open, so
	/// a probe passes over it rather than emit a stream past its level.
	#[test]
	fn a_level_past_the_device_maximum_is_refused() {
		let config = config(1920, 1088, 60, None);
		let max = StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_1;
		assert!(Level::h264(coded(1920, 1088), &config, max).is_err());
	}
}

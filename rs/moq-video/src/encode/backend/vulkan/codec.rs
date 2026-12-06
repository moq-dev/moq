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
	}
}

pub(super) fn operation(codec: Codec) -> vk::VideoCodecOperationFlagsKHR {
	match codec {
		Codec::H264 => vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
		Codec::H265 => vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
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
					level_idc: caps.max_level_idc,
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
				let mut profile = std_video!(StdVideoH265ProfileTierLevel {
					general_profile_idc: H265,
					general_level_idc: caps.max_level_idc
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
					max_transform_hierarchy_depth_inter: 2,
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
				let gop = vk::VideoEncodeH264RateControlInfoKHR::default()
					.flags(
						vk::VideoEncodeH264RateControlFlagsKHR::REGULAR_GOP
							| vk::VideoEncodeH264RateControlFlagsKHR::REFERENCE_PATTERN_FLAT,
					)
					.gop_frame_count(self.gop)
					.idr_period(self.gop)
					.temporal_layer_count(1);
				let mut info = info.layers(&layers);
				info.p_next = std::ptr::from_ref(&gop).cast();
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
				let gop = vk::VideoEncodeH265RateControlInfoKHR::default()
					.flags(
						vk::VideoEncodeH265RateControlFlagsKHR::REGULAR_GOP
							| vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT,
					)
					.gop_frame_count(self.gop)
					.idr_period(self.gop)
					.sub_layer_count(1);
				let mut info = info.layers(&layers);
				info.p_next = std::ptr::from_ref(&gop).cast();
				with(&mut info);
			}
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
		}
	}
}

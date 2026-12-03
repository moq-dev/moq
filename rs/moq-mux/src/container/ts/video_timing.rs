//! POC is a timestamp only when the stream declares a proportional clock.
//!
//! kodecs-h264 owns AVC syntax and kodecs-h265 HEVC syntax. Only owned POC state
//! survives between calls.

use std::sync::Arc;

use bytes::Bytes;
use moq_net::Timestamp;

use super::Unit;
use crate::container::ts::error::{Result, malformed};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Rate {
	numerator: u64,
	denominator: u32,
}

#[derive(Clone, Copy)]
struct Anchor {
	poc: i64,
	pts: Timestamp,
	rate: Rate,
}

#[derive(Default)]
pub(crate) struct Clock {
	pub temporal_poc: bool,
	avc: AvcPoc,
	hevc: Option<HevcPoc>,
	anchor: Option<Anchor>,
	avc_ctx: Option<Arc<kodecs_h264::Parser>>,
	avc_update: Option<Option<Arc<kodecs_h264::Parser>>>,
	hevc_ctx: Option<Arc<kodecs_h265::Parser>>,
	hevc_update: Option<Option<Arc<kodecs_h265::Parser>>>,
}

impl Clock {
	pub fn reset(&mut self) {
		self.avc = AvcPoc::default();
		self.hevc = None;
		self.anchor = None;
		self.avc_update = None;
		self.hevc_update = None;
	}

	pub fn commit(&mut self) {
		if let Some(ctx) = self.avc_update.take() {
			self.avc_ctx = ctx;
		}
		if let Some(ctx) = self.hevc_update.take() {
			self.hevc_ctx = ctx;
		}
	}

	fn stamp(&mut self, explicit: Option<Timestamp>, poc: i64, rate: Option<Rate>, reset: bool) -> Result<Timestamp> {
		if reset {
			self.anchor = None;
		}
		let Some(rate) = rate else {
			self.anchor = None;
			return explicit.ok_or_else(|| {
				malformed!("TS video access unit has no timestamp or signalled proportional POC clock")
			});
		};
		if let Some(pts) = explicit {
			self.anchor = Some(Anchor { poc, pts, rate });
			return Ok(pts);
		}
		let anchor = self
			.anchor
			.filter(|anchor| anchor.rate == rate)
			.ok_or_else(|| malformed!("TS video access unit has no timestamp anchor for its POC clock"))?;
		// Always measure from the explicit anchor, retaining fractional ticks rather
		// than accumulating the rounding error of a frame-by-frame increment.
		let scale = anchor
			.pts
			.scale()
			.ok_or_else(|| malformed!("TS video timestamp anchor has no timescale"))?;
		let scale = i128::from(scale.as_u64());
		let denominator = scale
			.checked_mul(rate.denominator.into())
			.ok_or_else(|| malformed!("TS video timestamp overflow"))?;
		let delta = (i128::from(poc) - i128::from(anchor.poc))
			.checked_mul(i128::from(rate.numerator))
			.and_then(|n| n.checked_mul(scale));
		let micros = i128::from(anchor.pts.value())
			.checked_mul(rate.denominator.into())
			.and_then(|n| n.checked_add(delta?))
			.and_then(|n| n.checked_mul(1_000_000))
			.and_then(|n| u64::try_from(n / denominator).ok())
			.ok_or_else(|| malformed!("TS video timestamp outside the media clock"))?;
		Ok(Timestamp::from_micros(micros)?)
	}

	pub fn avc<'a>(&mut self, unit: &Unit, params: impl Iterator<Item = &'a Bytes>) -> Result<Timestamp> {
		let parsed = (|| {
			let mut ctx = self.avc_ctx.clone().unwrap_or_default();
			let bootstrap: Vec<_> = if self.avc_ctx.is_none() {
				params.cloned().collect()
			} else {
				Vec::new()
			};
			for bytes in bootstrap.into_iter().chain(nals(&unit.data)?) {
				let nal = kodecs_h264::Nalu::new(&bytes).map_err(|err| err.to_string())?;
				if bytes[0] & 0x80 != 0 {
					return Err("AVC NAL sets forbidden_zero_bit".to_owned());
				}
				let header = nal.header;
				match header.type_ {
					kodecs_h264::NaluType::Sps => {
						Arc::make_mut(&mut ctx).parse_sps(&nal).map_err(|err| err.to_string())?;
					}
					kodecs_h264::NaluType::Pps => {
						Arc::make_mut(&mut ctx).parse_pps(&nal).map_err(|err| err.to_string())?;
					}
					kind if kind.is_slice() => {
						// A slice brings the PPS it names up to date with a changed SPS.
						let hdr = Arc::make_mut(&mut ctx)
							.parse_slice_header(nal)
							.map_err(|err| err.to_string())?
							.header;
						let pps = ctx.get_pps(hdr.pic_parameter_set_id).ok_or("missing AVC PPS")?;
						let sps = &pps.sps;
						let vui = &sps.vui_parameters;
						let rate = (self.temporal_poc
							&& sps.vui_parameters_present_flag
							&& vui.timing_info_present_flag
							&& vui.fixed_frame_rate_flag)
							.then(|| Rate {
								numerator: vui.num_units_in_tick.into(),
								denominator: vui.time_scale,
							});
						let picture = AvcSlice {
							idr: header.idr_pic_flag(),
							reference: header.ref_idc != 0,
							header: AvcHeader {
								frame_num: hdr.frame_num,
								pic_order_cnt_lsb: hdr.pic_order_cnt_lsb.into(),
								field_pic_flag: hdr.field_pic_flag,
								bottom_field_flag: hdr.bottom_field_flag,
								delta_pic_order_cnt_bottom: hdr.delta_pic_order_cnt_bottom,
								delta_pic_order_cnt: hdr.delta_pic_order_cnt,
								mmco5: hdr
									.dec_ref_pic_marking
									.inner
									.iter()
									.any(|op| op.memory_management_control_operation == 5),
							},
						};
						let sps = AvcSps::from(&**sps);
						let (poc, mmco5) = self.avc.compute(&picture, &sps)?;
						let idr = picture.idr;
						self.avc_update = Some(Some(ctx));
						return Ok((poc, rate, idr, mmco5));
					}
					_ => {}
				}
			}
			Err("missing AVC picture".to_owned())
		})();
		let (poc, rate, reset, mmco5) = match parsed {
			Ok(parsed) => parsed,
			Err(err) => {
				self.reset();
				self.avc_update = Some(None);
				return unit
					.pts
					.ok_or_else(|| malformed!("TS video timestamp cannot be derived: {err}"));
			}
		};
		let pts = self.stamp(unit.pts, poc, rate, reset)?;
		// MMCO 5 renumbers the current picture to zero for subsequent POC
		// derivation. Its presentation time is still the one just calculated.
		if mmco5 {
			self.anchor = rate.map(|rate| Anchor { poc: 0, pts, rate });
		}
		Ok(pts)
	}

	pub fn hevc<'a>(&mut self, unit: &Unit, params: impl Iterator<Item = &'a Bytes>) -> Result<Timestamp> {
		let parsed = (|| {
			let mut ctx = self.hevc_ctx.clone().unwrap_or_default();
			let bootstrap: Vec<_> = if self.hevc_ctx.is_none() {
				params.cloned().collect()
			} else {
				Vec::new()
			};
			for bytes in bootstrap.into_iter().chain(nals(&unit.data)?) {
				// Only parameter sets and slices bear on timing; a damaged SEI or metadata unit must
				// not cost the access unit its clock.
				let kind = kodecs_h265::NaluType::new(bytes.first().map_or(0, |byte| byte >> 1 & 0x3f));
				if !kind.is_vcl() && kind != kodecs_h265::NaluType::Sps && kind != kodecs_h265::NaluType::Pps {
					continue;
				}
				let nal = kodecs_h265::Nalu::new(&bytes).map_err(|err| err.to_string())?;
				let header = nal.header;
				match header.type_ {
					// Pictures are timed by their base layer, whose slices only reference its own sets.
					kodecs_h265::NaluType::Sps | kodecs_h265::NaluType::Pps if header.nuh_layer_id > 0 => {}
					kodecs_h265::NaluType::Sps => {
						Arc::make_mut(&mut ctx).parse_sps(&nal).map_err(|err| err.to_string())?;
					}
					kodecs_h265::NaluType::Pps => {
						// A refused PPS whose id reads drops that id from the parser, so only slices
						// naming it lose their clock; one without a readable id could leave any set stale.
						if let Err(err) = Arc::make_mut(&mut ctx).parse_pps(&nal) {
							kodecs_h264::BitReader::ebsp(nal.payload())
								.read_ue_max::<u32>(63)
								.map_err(|_| err.to_string())?;
						}
					}
					kind if kind.is_vcl() => {
						if header.nuh_layer_id > 0 {
							return Err("multilayer HEVC timing is unsupported".to_owned());
						}
						let (lsb, width, rate) = hevc_picture(Arc::make_mut(&mut ctx), nal)?;
						let reset = kind.is_idr() || kind.is_bla() || (kind.is_cra() && self.hevc.is_none());
						let max = 1i64 << width;
						let prev = self.hevc.unwrap_or_default();
						let msb = if reset {
							Some(0)
						} else if lsb < prev.lsb && prev.lsb - lsb >= max / 2 {
							prev.msb.checked_add(max)
						} else if lsb > prev.lsb && lsb - prev.lsb > max / 2 {
							prev.msb.checked_sub(max)
						} else {
							Some(prev.msb)
						}
						.ok_or("HEVC POC overflow")?;
						let poc = msb.checked_add(lsb).ok_or("HEVC POC overflow")?;
						// 8.3.1: prevTid0Pic is the last TemporalId 0 picture that is no RASL, RADL, or
						// sub-layer non-reference picture.
						if header.nuh_temporal_id() == 0 && !kind.is_rasl() && !kind.is_radl() && !kind.is_slnr() {
							self.hevc = Some(HevcPoc { msb, lsb });
						}
						self.hevc_update = Some(Some(ctx));
						return Ok((poc, rate, reset));
					}
					_ => {}
				}
			}
			Err("missing HEVC picture".to_owned())
		})();
		match parsed {
			Ok((poc, rate, reset)) => self.stamp(unit.pts, poc, rate, reset),
			Err(err) => {
				self.reset();
				self.hevc_update = Some(None);
				unit.pts
					.ok_or_else(|| malformed!("TS video timestamp cannot be derived: {err}"))
			}
		}
	}
}

/// The POC LSB, its width, and any proportional clock of the picture whose first slice segment
/// `nal` is. A slice brings the PPS it names up to date with a changed SPS.
fn hevc_picture(ctx: &mut kodecs_h265::Parser, nal: kodecs_h265::Nalu) -> Result<(i64, u32, Option<Rate>), String> {
	let hdr = ctx.parse_slice_header(nal).map_err(|err| err.to_string())?.header;
	// Only an access unit's first slice segment times it; a later or dependent one carries
	// no POC of its own.
	if !hdr.first_slice_segment_in_pic_flag {
		return Err("missing first independent HEVC slice".to_owned());
	}
	let pps = ctx.get_pps(hdr.pic_parameter_set_id).ok_or("missing HEVC PPS")?;
	let sps = &pps.sps;
	let vui = &sps.vui_parameters;
	let rate = (sps.vui_parameters_present_flag && vui.timing_info_present_flag && vui.poc_proportional_to_timing_flag)
		.then(|| Rate {
			numerator: u64::from(vui.num_units_in_tick) * (u64::from(vui.num_ticks_poc_diff_one_minus1) + 1),
			denominator: vui.time_scale,
		});
	let width = u32::from(sps.log2_max_pic_order_cnt_lsb_minus4) + 4;
	Ok((i64::from(hdr.pic_order_cnt_lsb), width, rate))
}

fn nals(data: &[u8]) -> Result<Vec<Bytes>, String> {
	let mut data = data;
	let mut nals = Vec::new();
	let mut iter = crate::codec::annexb::NalIterator::new(&mut data);
	for nal in iter.by_ref() {
		nals.push(nal.map_err(|err| err.to_string())?);
	}
	if let Some(nal) = iter.flush().map_err(|err| err.to_string())? {
		nals.push(nal);
	}
	Ok(nals)
}

#[derive(Default)]
struct AvcPoc {
	frame_num: i64,
	frame_offset: i64,
	ref_msb: i64,
	ref_lsb: i64,
	ref_top: i64,
	ref_bottom_field: bool,
	ref_mmco5: bool,
	mmco5: bool,
}

impl AvcPoc {
	fn compute(&mut self, slice: &AvcSlice, sps: &AvcSps) -> Result<(i64, bool), String> {
		let hdr = &slice.header;
		let idr = slice.idr;
		let reference = slice.reference;
		let frame = i64::from(hdr.frame_num);
		let offset = if idr || self.mmco5 {
			0
		} else if frame < self.frame_num {
			self.frame_offset
				.checked_add(1 << (sps.log2_max_frame_num_minus4 + 4))
				.ok_or("AVC frame number overflow")?
		} else {
			self.frame_offset
		};
		let (top, bottom, msb) = match sps.pic_order_cnt_type {
			0 => {
				let (prev_msb, prev_lsb) = if idr {
					(0, 0)
				} else if self.ref_mmco5 {
					(0, if self.ref_bottom_field { 0 } else { self.ref_top })
				} else {
					(self.ref_msb, self.ref_lsb)
				};
				let lsb = i64::from(hdr.pic_order_cnt_lsb);
				let max = 1 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
				let msb = if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
					prev_msb.checked_add(max)
				} else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
					prev_msb.checked_sub(max)
				} else {
					Some(prev_msb)
				}
				.ok_or("AVC POC overflow")?;
				let top = msb.checked_add(lsb).ok_or("AVC POC overflow")?;
				let bottom = top
					.checked_add(if hdr.field_pic_flag {
						0
					} else {
						i64::from(hdr.delta_pic_order_cnt_bottom)
					})
					.ok_or("AVC POC overflow")?;
				(top, bottom, msb)
			}
			1 | 2 => {
				let mut abs = offset.checked_add(frame).ok_or("AVC POC overflow")?;
				let base = if sps.pic_order_cnt_type == 2 {
					if idr {
						0
					} else {
						abs.checked_mul(2)
							.and_then(|n| n.checked_sub(i64::from(!reference)))
							.ok_or("AVC POC overflow")?
					}
				} else {
					let cycle = i64::from(sps.num_ref_frames_in_pic_order_cnt_cycle);
					if cycle == 0 {
						abs = 0;
					}
					if !reference && abs > 0 {
						abs -= 1;
					}
					let mut expected = 0i64;
					if abs > 0 {
						let offsets = &sps.offset_for_ref_frame[..cycle as usize];
						let sum: i64 = offsets.iter().map(|&n| i64::from(n)).sum();
						expected = ((abs - 1) / cycle).checked_mul(sum).ok_or("AVC POC overflow")?;
						for &n in &offsets[..=((abs - 1) % cycle) as usize] {
							expected = expected.checked_add(n.into()).ok_or("AVC POC overflow")?;
						}
					}
					if !reference {
						expected = expected
							.checked_add(sps.offset_for_non_ref_pic.into())
							.ok_or("AVC POC overflow")?;
					}
					expected
				};
				let top = base
					.checked_add(i64::from(hdr.delta_pic_order_cnt[0]))
					.ok_or("AVC POC overflow")?;
				let bottom = if sps.pic_order_cnt_type == 2 {
					Some(top)
				} else if hdr.field_pic_flag {
					top.checked_add(sps.offset_for_top_to_bottom_field.into())
				} else {
					top.checked_add(sps.offset_for_top_to_bottom_field.into())
						.and_then(|n| n.checked_add(hdr.delta_pic_order_cnt[1].into()))
				}
				.ok_or("AVC POC overflow")?;
				(top, bottom, 0)
			}
			_ => return Err("invalid AVC POC type".to_owned()),
		};
		let poc = if hdr.field_pic_flag {
			if hdr.bottom_field_flag { bottom } else { top }
		} else {
			top.min(bottom)
		};
		let mmco5 = hdr.mmco5;
		self.frame_num = if mmco5 { 0 } else { frame };
		self.frame_offset = if mmco5 { 0 } else { offset };
		self.mmco5 = mmco5;
		if reference {
			self.ref_msb = msb;
			self.ref_lsb = hdr.pic_order_cnt_lsb.into();
			self.ref_top = top - if mmco5 { poc } else { 0 };
			self.ref_bottom_field = hdr.field_pic_flag && hdr.bottom_field_flag;
			self.ref_mmco5 = mmco5;
		}
		Ok((poc, mmco5))
	}
}

#[derive(Clone, Copy, Default)]
struct HevcPoc {
	msb: i64,
	lsb: i64,
}

#[cfg(test)]
mod tests {
	use super::*;

	fn slice(frame: u16, lsb: u16, reference: bool, idr: bool) -> AvcSlice {
		AvcSlice {
			header: AvcHeader {
				frame_num: frame,
				pic_order_cnt_lsb: lsb.into(),
				..Default::default()
			},
			idr,
			reference,
		}
	}

	#[test]
	fn sparse_reordered_pocs_and_wrap_use_the_previous_reference() {
		let mut state = AvcPoc::default();
		let sps = AvcSps {
			pic_order_cnt_type: 0,
			log2_max_pic_order_cnt_lsb_minus4: 0,
			..Default::default()
		};
		for (frame, lsb, reference, expected) in [
			(0, 0, true, 0),
			(1, 6, true, 6),
			(2, 2, false, 2),
			(2, 7, false, 7),
			(2, 14, true, 14),
			(3, 2, true, 18),
			(4, 15, false, 15),
			(4, 4, true, 20),
		] {
			assert_eq!(
				state
					.compute(&slice(frame, lsb, reference, frame == 0), &sps)
					.unwrap()
					.0,
				expected
			);
		}
	}

	#[test]
	fn poc_types_one_and_two_keep_cycle_offsets_and_nonreference_pictures() {
		let mut sps = AvcSps {
			pic_order_cnt_type: 1,
			num_ref_frames_in_pic_order_cnt_cycle: 2,
			offset_for_non_ref_pic: -1,
			..Default::default()
		};
		sps.offset_for_ref_frame = vec![2, 4];
		let mut state = AvcPoc::default();
		for (frame, reference, expected) in [(0, true, 0), (1, true, 2), (2, true, 6), (3, false, 5), (3, true, 8)] {
			assert_eq!(
				state.compute(&slice(frame, 0, reference, frame == 0), &sps).unwrap().0,
				expected
			);
		}
		sps.pic_order_cnt_type = 2;
		let mut state = AvcPoc::default();
		for (frame, reference, expected) in [
			(0, true, 0),
			(15, true, 30),
			(0, false, 31),
			(0, true, 32),
			(1, true, 34),
		] {
			assert_eq!(
				state
					.compute(&slice(frame, 0, reference, frame == 0 && expected == 0), &sps)
					.unwrap()
					.0,
				expected
			);
		}
	}

	#[test]
	fn mmco_five_renumbers_future_pictures_without_reusing_the_old_clock() {
		let sps = AvcSps {
			pic_order_cnt_type: 0,
			log2_max_pic_order_cnt_lsb_minus4: 0,
			..Default::default()
		};
		let mut state = AvcPoc::default();
		state.compute(&slice(0, 0, true, true), &sps).unwrap();
		let mut reset = slice(1, 6, true, false);
		reset.header.mmco5 = true;
		assert_eq!(state.compute(&reset, &sps).unwrap(), (6, true));
		assert_eq!(state.compute(&slice(1, 2, true, false), &sps).unwrap().0, 2);
	}

	#[test]
	fn inferred_clock_rounds_only_after_combining_anchor_and_signed_poc_distance() {
		let mut clock = Clock::default();
		let rate = Some(Rate {
			numerator: 1001,
			denominator: 60_000,
		});
		let anchor = Timestamp::from_scale(123_123, 90_000).unwrap();
		clock.stamp(Some(anchor), 6, rate, true).unwrap();
		for poc in [2, 7, 12, 60_006] {
			let got = clock.stamp(None, poc, rate, false).unwrap();
			let expected = (123_123i128 * 2 + (i128::from(poc) - 6) * 3003) * 1_000_000 / 180_000;
			assert_eq!(got.as_micros().unwrap(), expected as u128);
		}
		assert!(
			clock.stamp(None, 0, rate, true).is_err(),
			"a new POC epoch needs its own anchor"
		);
		assert!(
			clock.stamp(None, 1, None, false).is_err(),
			"a missing clock never repeats an earlier PTS"
		);
	}

	#[test]
	fn hevc_times_only_a_first_slice_segment() {
		// An x265 200x130 IDR in two slices: its parameter sets and each slice's header and first bytes.
		const VPS: &str = "40010c01ffff01600000030090000003000003003c959009";
		const SPS: &str = "42010101600000030090000003000003003ca01920227c996564b932bc05a020000003002000000303cc0192cdc003d08000f42440";
		const PPS: &str = "4401c173d109";
		const FIRST: &str = "2801af08215d24c2e22387bd390c";
		const SECOND: &str = "2801273c20c545a614f2e3ccfffb5b87";
		let hex = |s: &str| -> Vec<u8> {
			(0..s.len())
				.step_by(2)
				.map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
				.collect()
		};
		let mut ctx = kodecs_h265::Parser::default();
		ctx.parse_vps(&kodecs_h265::Nalu::new(&hex(VPS)).unwrap()).unwrap();
		ctx.parse_sps(&kodecs_h265::Nalu::new(&hex(SPS)).unwrap()).unwrap();
		ctx.parse_pps(&kodecs_h265::Nalu::new(&hex(PPS)).unwrap()).unwrap();

		let first = hex(FIRST);
		assert_eq!(
			hevc_picture(&mut ctx, kodecs_h265::Nalu::new(&first).unwrap())
				.unwrap()
				.0,
			0
		);

		// The second slice parses, but carries a POC only by inheritance from the first.
		let second = hex(SECOND);
		assert!(ctx.parse_slice_header(kodecs_h265::Nalu::new(&second).unwrap()).is_ok());
		assert!(hevc_picture(&mut ctx, kodecs_h265::Nalu::new(&second).unwrap()).is_err());

		// Neither an SEI with an invalid header (nuh_temporal_id_plus1 0) nor a truncated PPS of
		// an id the picture does not use costs it its POC.
		let mut data = Vec::new();
		for nal in [
			hex(VPS),
			hex(SPS),
			hex(PPS),
			vec![0x4e, 0x00, 0x05],
			vec![0x44, 0x01, 0x50],
			first,
		] {
			data.extend_from_slice(&[0, 0, 0, 1]);
			data.extend_from_slice(&nal);
		}
		let unit = Unit {
			data: data.into(),
			pts: Some(Timestamp::from_micros(0).unwrap()),
			reorder: None,
			end_sequence: false,
			parameters: false,
			_retained: super::super::Retained::new(Arc::default()),
		};
		let mut clock = Clock::default();
		clock.hevc(&unit, std::iter::empty()).unwrap();
		assert!(clock.hevc.is_some());
	}
}

#[derive(Default)]
struct AvcSlice {
	header: AvcHeader,
	idr: bool,
	reference: bool,
}
#[derive(Default)]
struct AvcHeader {
	frame_num: u16,
	pic_order_cnt_lsb: u32,
	field_pic_flag: bool,
	bottom_field_flag: bool,
	delta_pic_order_cnt_bottom: i32,
	delta_pic_order_cnt: [i32; 2],
	mmco5: bool,
}
#[derive(Default)]
struct AvcSps {
	pic_order_cnt_type: u8,
	log2_max_frame_num_minus4: u8,
	log2_max_pic_order_cnt_lsb_minus4: u8,
	offset_for_non_ref_pic: i32,
	offset_for_top_to_bottom_field: i32,
	num_ref_frames_in_pic_order_cnt_cycle: u8,
	offset_for_ref_frame: Vec<i32>,
}
impl From<&kodecs_h264::Sps> for AvcSps {
	fn from(sps: &kodecs_h264::Sps) -> Self {
		let cycle = usize::from(sps.num_ref_frames_in_pic_order_cnt_cycle);
		Self {
			pic_order_cnt_type: sps.pic_order_cnt_type,
			log2_max_frame_num_minus4: sps.log2_max_frame_num_minus4,
			log2_max_pic_order_cnt_lsb_minus4: sps.log2_max_pic_order_cnt_lsb_minus4,
			offset_for_non_ref_pic: sps.offset_for_non_ref_pic,
			offset_for_top_to_bottom_field: sps.offset_for_top_to_bottom_field,
			num_ref_frames_in_pic_order_cnt_cycle: sps.num_ref_frames_in_pic_order_cnt_cycle,
			offset_for_ref_frame: sps.offset_for_ref_frame[..cycle].to_vec(),
		}
	}
}

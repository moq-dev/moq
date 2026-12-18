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

impl Rate {
	/// A clock of `numerator / denominator` seconds per POC step; `None` unless both are
	/// positive, as the VUI requires (E.2.1), so a malformed one signals no clock.
	fn new(numerator: u64, denominator: u32) -> Option<Self> {
		(numerator > 0 && denominator > 0).then_some(Self { numerator, denominator })
	}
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
	/// Updated in place as each access unit parses, since kodecs-h264's parser has no `Clone` to
	/// stage an update with, and dropped when a parameter set fails.
	avc_ctx: Option<kodecs_h264::Parser>,
	hevc_ctx: Option<Arc<kodecs_h265::Parser>>,
	hevc_update: Option<Option<Arc<kodecs_h265::Parser>>>,
	/// The retained parameter-set revision last offered by [`bootstrap`](Self::bootstrap).
	bootstrapped: Option<u64>,
}

impl Clock {
	pub fn reset(&mut self) {
		self.avc = AvcPoc::default();
		self.hevc = None;
		self.anchor = None;
		self.hevc_update = None;
	}

	/// Whether to parse the splitter's retained parameter sets, at `revision`, ahead of the next
	/// access unit. Only a clock without a parser context needs them, and each revision is offered
	/// once: sets the parser refuses would otherwise be re-parsed for every picture until new ones
	/// arrive. Sets carried inline in an access unit are always parsed.
	pub fn bootstrap(&mut self, revision: u64) -> bool {
		let primed = self.avc_ctx.is_some() || self.hevc_ctx.is_some();
		!primed && self.bootstrapped.replace(revision) != Some(revision)
	}

	pub fn commit(&mut self) {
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
			// Division truncates toward zero, so a negative time under a microsecond would read as 0.
			.filter(|n| *n >= 0)
			.and_then(|n| u64::try_from(n / denominator).ok())
			.ok_or_else(|| malformed!("TS video timestamp outside the media clock"))?;
		Ok(Timestamp::from_micros(micros)?)
	}

	pub fn avc<'a>(&mut self, unit: &Unit, params: impl Iterator<Item = &'a Bytes>) -> Result<Timestamp> {
		let bootstrap: Vec<_> = match self.avc_ctx {
			None => params.cloned().collect(),
			Some(_) => Vec::new(),
		};
		// The assembly already bounds an access unit, so the parser needs no budget of its own.
		let mut ctx = self
			.avc_ctx
			.take()
			.unwrap_or_else(|| kodecs_h264::Parser::new(usize::MAX));
		let parsed = (|| {
			for bytes in bootstrap.into_iter().chain(nals(&unit.data).map_err(Failure::Picture)?) {
				// Only parameter sets and slice headers (whole slices or data partition A) bear on
				// timing; a damaged SEI or extension unit must not cost the access unit its clock.
				let kind = bytes.first().map(|byte| byte & 0x1f);
				if !matches!(kind, Some(1 | 2 | 5 | 7 | 8)) {
					continue;
				}
				let failure = if matches!(kind, Some(7 | 8)) {
					Failure::Sets
				} else {
					Failure::Picture
				};
				let header = kodecs_h264::Nalu::new(&bytes, usize::MAX)
					.map_err(|err| failure(err.to_string()))?
					.header;
				// Parameter sets are stored, and an updated SPS brings the PPSs naming it up to date.
				let kodecs_h264::Unit::Slice { header: hdr, sps, .. } =
					ctx.parse(&bytes).map_err(|err| failure(err.to_string()))?
				else {
					continue;
				};
				let rate = sps
					.vui
					.as_ref()
					.and_then(|vui| vui.timing)
					.filter(|timing| self.temporal_poc && timing.fixed_frame_rate)
					.and_then(|timing| Rate::new(timing.num_units_in_tick.into(), timing.time_scale));
				let picture = AvcSlice {
					idr: header.type_ == kodecs_h264::NaluType::SliceIdr,
					reference: header.ref_idc != 0,
					header: AvcHeader {
						frame_num: hdr.frame_num,
						pic_order_cnt_lsb: hdr.pic_order_cnt_lsb,
						field_pic: hdr.field_pic,
						bottom_field: hdr.bottom_field,
						delta_pic_order_cnt_bottom: hdr.delta_pic_order_cnt_bottom,
						delta_pic_order_cnt: hdr.delta_pic_order_cnt,
						mmco5: match &hdr.marking {
							Some(kodecs_h264::Marking::Adaptive(ops)) => ops.contains(&kodecs_h264::Mmco::ForgetAll),
							_ => false,
						},
					},
				};
				let sps = AvcSps {
					log2_max_frame_num: sps.log2_max_frame_num,
					pic_order_cnt: sps.pic_order_cnt.clone(),
				};
				let (poc, mmco5) = self.avc.compute(&picture, &sps).map_err(Failure::Picture)?;
				return Ok((poc, rate, picture.idr, mmco5));
			}
			Err(Failure::Picture("missing AVC picture".to_owned()))
		})();
		let (poc, rate, reset, mmco5) = match parsed {
			Ok(parsed) => {
				self.avc_ctx = Some(ctx);
				parsed
			}
			Err(failure) => {
				self.reset();
				if let Failure::Picture(_) = failure {
					self.avc_ctx = Some(ctx);
				}
				return unit
					.pts
					.ok_or_else(|| malformed!("TS video timestamp cannot be derived: {failure}"));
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
		// The assembly already bounds an access unit, so the parser needs no budget of its own.
		let mut ctx = self
			.hevc_ctx
			.clone()
			.unwrap_or_else(|| Arc::new(kodecs_h265::Parser::new(usize::MAX)));
		let parsed = (|| {
			let bootstrap: Vec<_> = if self.hevc_ctx.is_none() {
				params.cloned().collect()
			} else {
				Vec::new()
			};
			for bytes in bootstrap.into_iter().chain(nals(&unit.data).map_err(Failure::Picture)?) {
				// Only parameter sets and slices bear on timing; a damaged SEI or metadata unit must
				// not cost the access unit its clock.
				let kind = kodecs_h265::NaluType::new(bytes.first().map_or(0, |byte| byte >> 1 & 0x3f));
				if !kind.is_vcl() && kind != kodecs_h265::NaluType::Sps && kind != kodecs_h265::NaluType::Pps {
					continue;
				}
				let failure = if kind.is_vcl() { Failure::Picture } else { Failure::Sets };
				let nal = kodecs_h265::Nalu::new(&bytes, usize::MAX).map_err(|err| failure(err.to_string()))?;
				let header = nal.header;
				match header.type_ {
					// Pictures are timed by their base layer, whose slices only reference its own sets.
					kodecs_h265::NaluType::Sps | kodecs_h265::NaluType::Pps if header.nuh_layer_id > 0 => {}
					kodecs_h265::NaluType::Sps => {
						Arc::make_mut(&mut ctx)
							.parse_sps(&nal)
							.map_err(|err| Failure::Sets(err.to_string()))?;
					}
					kodecs_h265::NaluType::Pps => {
						// A refused PPS whose id reads drops that id from the parser, so only slices
						// naming it lose their clock; one without a readable id could leave any set stale.
						if let Err(err) = Arc::make_mut(&mut ctx).parse_pps(&nal) {
							kodecs_h265::Pps::peek_id(nal.payload()).map_err(|_| Failure::Sets(err.to_string()))?;
						}
					}
					kind if kind.is_vcl() => {
						if header.nuh_layer_id > 0 {
							return Err(Failure::Picture("multilayer HEVC timing is unsupported".to_owned()));
						}
						let (lsb, width, rate) =
							hevc_picture(Arc::make_mut(&mut ctx), nal).map_err(Failure::Picture)?;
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
						.ok_or_else(|| Failure::Picture("HEVC POC overflow".to_owned()))?;
						let poc = msb
							.checked_add(lsb)
							.ok_or_else(|| Failure::Picture("HEVC POC overflow".to_owned()))?;
						// 8.3.1: prevTid0Pic is the last TemporalId 0 picture that is no RASL, RADL, or
						// sub-layer non-reference picture.
						if header.nuh_temporal_id() == 0 && !kind.is_rasl() && !kind.is_radl() && !kind.is_slnr() {
							self.hevc = Some(HevcPoc { msb, lsb });
						}
						return Ok((poc, rate, reset));
					}
					_ => {}
				}
			}
			Err(Failure::Picture("missing HEVC picture".to_owned()))
		})();
		match parsed {
			Ok((poc, rate, reset)) => {
				self.hevc_update = Some(Some(ctx));
				self.stamp(unit.pts, poc, rate, reset)
			}
			Err(failure) => {
				self.reset();
				self.hevc_update = Some(match failure {
					Failure::Picture(_) => Some(ctx),
					Failure::Sets(_) => None,
				});
				unit.pts
					.ok_or_else(|| malformed!("TS video timestamp cannot be derived: {failure}"))
			}
		}
	}
}

/// Why an access unit's timing failed to parse, which decides whether the parser survives it.
enum Failure {
	/// A parameter set was refused in a way that could leave the parser's sets stale.
	Sets(String),
	/// The picture was refused, leaving the parser's sets intact: kodecs drops only the PPS a
	/// slice names when that PPS no longer parses.
	Picture(String),
}

impl std::fmt::Display for Failure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Sets(err) | Self::Picture(err) => f.write_str(err),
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
		.then(|| {
			Rate::new(
				u64::from(vui.num_units_in_tick) * (u64::from(vui.num_ticks_poc_diff_one_minus1) + 1),
				vui.time_scale,
			)
		})
		.flatten();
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
	ref_mmco5: bool,
	mmco5: bool,
}

impl AvcPoc {
	/// The picture order count of a frame or field (8.2.1).
	fn compute(&mut self, slice: &AvcSlice, sps: &AvcSps) -> Result<(i64, bool), String> {
		let hdr = &slice.header;
		let idr = slice.idr;
		let reference = slice.reference;
		let frame = i64::from(hdr.frame_num);
		let offset = if idr || self.mmco5 {
			0
		} else if frame < self.frame_num {
			self.frame_offset
				.checked_add(1 << sps.log2_max_frame_num)
				.ok_or("AVC frame number overflow")?
		} else {
			self.frame_offset
		};
		let (top, bottom, msb) = match &sps.pic_order_cnt {
			kodecs_h264::PicOrderCnt::Lsb { log2_max_lsb } => {
				let (prev_msb, prev_lsb) = if idr {
					(0, 0)
				} else if self.ref_mmco5 {
					(0, self.ref_top)
				} else {
					(self.ref_msb, self.ref_lsb)
				};
				let lsb = i64::from(hdr.pic_order_cnt_lsb);
				let max = 1 << *log2_max_lsb;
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
					.checked_add(i64::from(hdr.delta_pic_order_cnt_bottom))
					.ok_or("AVC POC overflow")?;
				(top, bottom, msb)
			}
			kodecs_h264::PicOrderCnt::Decode => {
				let abs = offset.checked_add(frame).ok_or("AVC POC overflow")?;
				let top = if idr {
					0
				} else {
					abs.checked_mul(2)
						.and_then(|n| n.checked_sub(i64::from(!reference)))
						.ok_or("AVC POC overflow")?
				};
				(top, top, 0)
			}
			kodecs_h264::PicOrderCnt::Cycle {
				offset_for_non_ref_pic,
				offset_for_top_to_bottom_field,
				offset_for_ref_frame: offsets,
				..
			} => {
				let mut abs = offset.checked_add(frame).ok_or("AVC POC overflow")?;
				let cycle = offsets.len() as i64;
				if cycle == 0 {
					abs = 0;
				}
				if !reference && abs > 0 {
					abs -= 1;
				}
				let mut expected = 0i64;
				if abs > 0 {
					let sum: i64 = offsets.iter().map(|&n| i64::from(n)).sum();
					expected = ((abs - 1) / cycle).checked_mul(sum).ok_or("AVC POC overflow")?;
					for &n in &offsets[..=((abs - 1) % cycle) as usize] {
						expected = expected.checked_add(n.into()).ok_or("AVC POC overflow")?;
					}
				}
				if !reference {
					expected = expected
						.checked_add((*offset_for_non_ref_pic).into())
						.ok_or("AVC POC overflow")?;
				}
				let top = expected
					.checked_add(i64::from(hdr.delta_pic_order_cnt[0]))
					.ok_or("AVC POC overflow")?;
				let bottom = top
					.checked_add((*offset_for_top_to_bottom_field).into())
					.and_then(|n| n.checked_add(hdr.delta_pic_order_cnt[1].into()))
					.ok_or("AVC POC overflow")?;
				(top, bottom, 0)
			}
		};
		// A field omits the bottom deltas, which parse as 0, so the frame formulas give each field's
		// count, and after MMCO 5 a field's `ref_top` is 0 as 8.2.1.1 sets for a bottom one.
		let poc = match (hdr.field_pic, hdr.bottom_field) {
			(false, _) => top.min(bottom),
			(true, false) => top,
			(true, true) => bottom,
		};
		let mmco5 = hdr.mmco5;
		self.frame_num = if mmco5 { 0 } else { frame };
		self.frame_offset = if mmco5 { 0 } else { offset };
		self.mmco5 = mmco5;
		if reference {
			self.ref_msb = msb;
			self.ref_lsb = hdr.pic_order_cnt_lsb.into();
			self.ref_top = top - if mmco5 { poc } else { 0 };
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

	fn slice(frame: u32, lsb: u16, reference: bool, idr: bool) -> AvcSlice {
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

	/// POC type 0 with a four-bit LSB, the narrowest the syntax allows.
	fn lsb_sps() -> AvcSps {
		AvcSps {
			log2_max_frame_num: 4,
			pic_order_cnt: kodecs_h264::PicOrderCnt::Lsb { log2_max_lsb: 4 },
		}
	}

	#[test]
	fn sparse_reordered_pocs_and_wrap_use_the_previous_reference() {
		let mut state = AvcPoc::default();
		let sps = lsb_sps();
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
			log2_max_frame_num: 4,
			pic_order_cnt: kodecs_h264::PicOrderCnt::Cycle {
				delta_always_zero: false,
				offset_for_non_ref_pic: -1,
				offset_for_top_to_bottom_field: 0,
				offset_for_ref_frame: vec![2, 4],
			},
		};
		let mut state = AvcPoc::default();
		for (frame, reference, expected) in [(0, true, 0), (1, true, 2), (2, true, 6), (3, false, 5), (3, true, 8)] {
			assert_eq!(
				state.compute(&slice(frame, 0, reference, frame == 0), &sps).unwrap().0,
				expected
			);
		}
		sps.pic_order_cnt = kodecs_h264::PicOrderCnt::Decode;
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
		let sps = lsb_sps();
		let mut state = AvcPoc::default();
		state.compute(&slice(0, 0, true, true), &sps).unwrap();
		let mut reset = slice(1, 6, true, false);
		reset.header.mmco5 = true;
		assert_eq!(state.compute(&reset, &sps).unwrap(), (6, true));
		assert_eq!(state.compute(&slice(1, 2, true, false), &sps).unwrap().0, 2);
	}

	/// A time before the media clock's zero is refused, even one under a microsecond that integer
	/// division would truncate to 0.
	#[test]
	fn inferred_clock_refuses_a_negative_time() {
		let mut clock = Clock::default();
		let rate = Rate::new(1, 1_000_000_000);
		clock
			.stamp(Some(Timestamp::from_scale(0, 90_000).unwrap()), 1, rate, true)
			.unwrap();
		assert!(clock.stamp(None, 0, rate, false).is_err());
		assert_eq!(clock.stamp(None, 2, rate, false).unwrap().as_micros().unwrap(), 0);
	}

	/// The VUI requires both terms positive, so a zero signals no clock rather than dividing by it.
	#[test]
	fn a_zero_vui_term_signals_no_clock() {
		assert!(Rate::new(0, 90_000).is_none());
		assert!(Rate::new(1, 0).is_none());
		assert!(Rate::new(1, 90_000).is_some());
	}

	#[test]
	fn inferred_clock_rounds_only_after_combining_anchor_and_signed_poc_distance() {
		let mut clock = Clock::default();
		let rate = Rate::new(1001, 60_000);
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

	/// Each field of a pair takes its own count: the top field's, or the bottom's past
	/// `offset_for_top_to_bottom_field`.
	#[test]
	fn fields_take_their_own_parity_count() {
		let field = |frame, lsb, bottom, idr| {
			let mut slice = slice(frame, lsb, true, idr);
			slice.header.field_pic = true;
			slice.header.bottom_field = bottom;
			slice
		};
		let mut state = AvcPoc::default();
		for (frame, lsb, bottom, expected) in [(0, 0, false, 0), (0, 1, true, 1), (1, 4, false, 4), (1, 5, true, 5)] {
			assert_eq!(
				state
					.compute(&field(frame, lsb, bottom, expected == 0), &lsb_sps())
					.unwrap()
					.0,
				expected
			);
		}
		let sps = AvcSps {
			log2_max_frame_num: 4,
			pic_order_cnt: kodecs_h264::PicOrderCnt::Cycle {
				delta_always_zero: true,
				offset_for_non_ref_pic: 0,
				offset_for_top_to_bottom_field: 1,
				offset_for_ref_frame: vec![2],
			},
		};
		let mut state = AvcPoc::default();
		for (frame, bottom, expected) in [(0, false, 0), (0, true, 1), (1, false, 2), (1, true, 3)] {
			assert_eq!(
				state
					.compute(&field(frame, 0, bottom, frame == 0 && !bottom), &sps)
					.unwrap()
					.0,
				expected
			);
		}
	}

	// libx264's Constrained Baseline 64x64 stream: its SPS, PPS, and the start of its IDR slice.
	const SPS: [u8; 23] = [
		0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00,
		0xf0, 0x3c, 0x48, 0x99, 0x20,
	];
	const PPS: [u8; 5] = [0x68, 0xcb, 0x83, 0xcb, 0x20];
	const IDR: [u8; 12] = [0x65, 0x88, 0x84, 0x1d, 0xf1, 0x08, 0x8a, 0xb8, 0x30, 0x21, 0x69, 0xc0];

	fn annexb(nals: &[&[u8]]) -> Vec<u8> {
		nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat()).collect()
	}

	fn unit(nals: &[&[u8]]) -> Unit {
		Unit {
			data: annexb(nals).into(),
			pts: Some(Timestamp::from_micros(0).unwrap()),
			reorder: None,
			end_sequence: false,
			_retained: super::super::Retained::new(Arc::default()),
		}
	}

	/// Only parameter sets and slices reach the AVC parser, so an SEI with a damaged header
	/// costs no access unit its clock.
	#[test]
	fn avc_skips_a_damaged_sei() {
		// An SEI setting forbidden_zero_bit.
		let mut clock = Clock::default();
		clock
			.avc(&unit(&[&SPS, &PPS, &[0x86, 0x05], &IDR]), std::iter::empty())
			.unwrap();
		assert!(clock.avc_ctx.is_some(), "the damaged SEI dropped the parser");
	}

	/// A retained set the parser refuses, here a PPS the splitter kept after reading only its id,
	/// is parsed once per snapshot, not once per picture, and new retained sets are still taken.
	#[test]
	fn avc_bootstrap_parses_each_retained_snapshot_once() {
		// pic_parameter_set_id 1, cut short after its first flags.
		const TRUNCATED: [u8; 2] = [0x68, 0x4e];
		let pts = Timestamp::from_micros(0).unwrap();
		let mut split = crate::codec::h264::Split::new();
		let decode = |split: &mut crate::codec::h264::Split, nals: &[&[u8]]| {
			split.decode(&annexb(nals), pts).unwrap();
			split.flush(pts).unwrap();
		};
		decode(&mut split, &[&SPS, &PPS, &TRUNCATED, &IDR]);

		let mut clock = Clock::default();
		clock
			.avc(&unit(&[&SPS, &PPS, &TRUNCATED, &IDR]), std::iter::empty())
			.unwrap();
		assert!(clock.avc_ctx.is_none(), "the truncated PPS is refused");
		let mut offered = 0;
		for _ in 0..4 {
			if clock.bootstrap(split.revision()) {
				offered += 1;
				clock.avc(&unit(&[&IDR]), split.params().nals()).unwrap();
			}
		}
		assert_eq!(offered, 1);
		assert!(clock.avc_ctx.is_none());

		// A keyframe redefining the PPSs drops the truncated one, and the clock recovers from it.
		decode(&mut split, &[&PPS, &IDR]);
		assert!(clock.bootstrap(split.revision()));
		clock.avc(&unit(&[&IDR]), split.params().nals()).unwrap();
		assert!(clock.avc_ctx.is_some());
		assert!(!clock.bootstrap(split.revision() + 1), "a primed clock needs no sets");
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
		let mut ctx = kodecs_h265::Parser::new(usize::MAX);
		ctx.parse_vps(&kodecs_h265::Nalu::new(&hex(VPS), usize::MAX).unwrap())
			.unwrap();
		ctx.parse_sps(&kodecs_h265::Nalu::new(&hex(SPS), usize::MAX).unwrap())
			.unwrap();
		ctx.parse_pps(&kodecs_h265::Nalu::new(&hex(PPS), usize::MAX).unwrap())
			.unwrap();

		let first = hex(FIRST);
		assert_eq!(
			hevc_picture(&mut ctx, kodecs_h265::Nalu::new(&first, usize::MAX).unwrap())
				.unwrap()
				.0,
			0
		);

		// The second slice parses, but carries a POC only by inheritance from the first.
		let second = hex(SECOND);
		assert!(
			ctx.parse_slice_header(kodecs_h265::Nalu::new(&second, usize::MAX).unwrap())
				.is_ok()
		);
		assert!(hevc_picture(&mut ctx, kodecs_h265::Nalu::new(&second, usize::MAX).unwrap()).is_err());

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
	frame_num: u32,
	pic_order_cnt_lsb: u32,
	field_pic: bool,
	bottom_field: bool,
	delta_pic_order_cnt_bottom: i32,
	delta_pic_order_cnt: [i32; 2],
	mmco5: bool,
}
struct AvcSps {
	log2_max_frame_num: u8,
	pic_order_cnt: kodecs_h264::PicOrderCnt,
}

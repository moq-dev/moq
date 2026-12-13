//! A decoder hint for cameras whose SPS leaves the reorder depth implicit.

use bytes::Bytes;
use kodecs_h264::{PicOrderCnt, Sps};

use crate::codec::{BitWriter, annexb};

/// Rewrite every applicable SPS, retaining start codes and all other NALs verbatim.
/// An access unit without a replacement keeps its original allocation.
pub(super) fn declare(payload: &mut Bytes) {
	let mut out = Vec::new();
	let mut copied = 0;
	let mut next = annexb::find_start_code(payload);
	while let Some((offset, len)) = next {
		let start = offset + len;
		next = annexb::find_start_code(&payload[start..]).map(|(at, len)| (start + at, len));
		let end = next.map_or(payload.len(), |(at, _)| at);
		let nal = &payload[start..end];
		if nal.first().is_some_and(|header| header & 0x1f == super::NAL_TYPE_SPS)
			&& let Some(rbsp) = restriction(nal)
		{
			out.extend_from_slice(&payload[copied..=start]);
			kodecs_h264::escape(&rbsp, &mut out);
			copied = end;
		}
	}
	if copied != 0 {
		out.extend_from_slice(&payload[copied..]);
		*payload = out.into();
	}
}

fn restriction(nal: &[u8]) -> Option<Vec<u8>> {
	// Annex B trailing_zero_8bits aren't part of the SPS.
	let nal = &nal[..=nal.iter().rposition(|&byte| byte != 0)?];
	let sps = Sps::parse(nal, usize::MAX).ok()?;
	let buffering = sps.max_num_ref_frames.max(1);
	if sps.pic_order_cnt != PicOrderCnt::Decode
		|| sps.vui.as_ref().is_some_and(|vui| vui.restriction.is_some())
		|| buffering > sps.max_dpb_frames
	{
		return None;
	}

	// The last syntax bit before rbsp_stop_one_bit is the absent VUI or
	// bitstream_restriction flag. Preserve even the original scaling list syntax.
	let rbsp = annexb::rbsp_bytes(nal, 1)?;
	let prefix = rbsp
		.len()
		.checked_mul(8)?
		.checked_sub(rbsp.last()?.trailing_zeros() as usize + 2)?;
	let mut out = BitWriter::default();
	for at in 0..prefix {
		out.push(rbsp[at / 8] & (0x80 >> (at % 8)) != 0);
	}
	if sps.vui.is_none() {
		out.push(true);
		out.write(8, 0); // aspect ratio through pic_struct_present_flag
	}
	out.push(true); // bitstream_restriction_flag
	out.push(true); // motion_vectors_over_pic_boundaries_flag
	// H.264 (06/2026) E.2.1 inferred denominators and motion vector lengths, followed by
	// max_num_reorder_frames and max_dec_frame_buffering, all ue(v).
	for value in [2, 1, 15, 15, 0, buffering] {
		let code = value + 1;
		out.write(2 * code.ilog2() as u8 + 1, code.into());
	}
	out.push(true); // rbsp_stop_one_bit
	Some(out.finish())
}

#[cfg(test)]
mod test;

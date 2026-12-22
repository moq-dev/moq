//! Presentation order for a codec that returns pictures in decode order.
//!
//! VideoToolbox hands each picture back before the call that decoded it
//! returns, so a stream with B-frames comes out in decode order. Its
//! `EnableTemporalProcessing` flag only permits it to delay a callback and, on
//! Apple silicon, it does not. So the backend holds pictures here, sorted by
//! timestamp, and releases the earliest once more are held than the stream can
//! reorder: by definition no later picture in decode order presents ahead of
//! it then.
//!
//! The depth comes from the active SPS, as Chromium's VideoToolbox decoder
//! takes it: H.264 `max_num_reorder_frames` (E.2.1, inferred when the VUI
//! leaves it out) and HEVC `sps_max_num_reorder_pics` at the highest sub-layer.
//! A stream whose SPS rules reordering out holds nothing, so each picture
//! leaves with the call that decoded it.

use std::collections::VecDeque;

use moq_net::Timestamp;

use super::Codec;

/// The pictures of a sequence that may still have an earlier one to come.
pub(super) struct Reorder<T> {
	/// How many pictures may precede another in decode order and follow it in
	/// presentation order.
	depth: usize,
	/// Earliest first. Timestamps are all scaled, so they order totally.
	held: VecDeque<(Timestamp, T)>,
}

impl<T> Default for Reorder<T> {
	fn default() -> Self {
		Self {
			depth: 0,
			held: VecDeque::new(),
		}
	}
}

impl<T> Reorder<T> {
	/// Switch to a new sequence's depth. Pictures already held leave as later
	/// ones push them out, or at [`Reorder::drain`].
	pub(super) fn set_depth(&mut self, depth: usize) {
		self.depth = depth;
	}

	/// Hold a decoded picture, moving into `ready` every picture that can no
	/// longer have an earlier one still to come.
	///
	/// `timestamp` must be scaled: an unscaled one orders against no scaled one.
	pub(super) fn push(&mut self, timestamp: Timestamp, picture: T, ready: &mut VecDeque<T>) {
		// After any equal timestamp, so a tie keeps decode order.
		let at = self.held.partition_point(|(held, _)| *held <= timestamp);
		self.held.insert(at, (timestamp, picture));
		while self.held.len() > self.depth {
			let (_, picture) = self.held.pop_front().expect("more held than the depth");
			ready.push_back(picture);
		}
	}

	/// Move every held picture into `ready`, at the end of a stream.
	pub(super) fn drain(&mut self, ready: &mut VecDeque<T>) {
		ready.extend(self.held.drain(..).map(|(_, picture)| picture));
	}
}

/// The deepest reordering any H.264 or H.265 stream can do: no decoded
/// picture buffer holds more than 16 frames (H.264 A.3.1, H.265 A.4.2).
const MAX_DEPTH: usize = 16;

/// The reorder depth an SPS NAL unit, header included, declares.
///
/// An SPS this cannot read gets the deepest a conforming stream can reorder:
/// VideoToolbox may still decode it, and holding too many pictures costs
/// latency where holding too few would show them out of order.
pub(super) fn depth(codec: Codec, sps: &[u8]) -> usize {
	let depth = match codec {
		// The tolerant parser, which keeps the fields before a VUI it refuses.
		Codec::H264 => kodecs_h264::SpsMetadata::parse(sps, usize::MAX)
			.ok()
			.map(|sps| usize::from(h264_depth(&sps))),
		// The reorder depth precedes the VUI, so a VUI this parser refuses
		// leaves it readable.
		Codec::H265 => kodecs_h265::Sps::parse(sps, usize::MAX)
			.or_else(|_| kodecs_h265::Sps::parse_without_vui(sps, usize::MAX))
			.ok()
			.map(|sps| sps.max_num_reorder_pics[usize::from(sps.max_sub_layers_minus1)].into()),
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => Some(0),
	};
	depth.unwrap_or_else(|| {
		tracing::warn!(
			codec = codec.label(),
			"unreadable SPS; reordering as deep as any stream can"
		);
		MAX_DEPTH
	})
}

/// H.264 `max_num_reorder_frames`, or what E.2.1 infers when the VUI leaves it
/// out or does not parse.
fn h264_depth(sps: &kodecs_h264::SpsMetadata) -> u8 {
	// Picture order count type 2 outputs in decode order (8.2.1.3).
	if sps.pic_order_cnt == kodecs_h264::PicOrderCnt::Decode {
		return 0;
	}
	if let Ok(Some(restriction)) = sps.vui.as_ref().map(|vui| vui.as_ref().and_then(|vui| vui.restriction)) {
		return restriction.max_num_reorder_frames;
	}
	// The intra profiles with constraint_set3_flag code no inter pictures.
	let constraint_set3 = sps.constraint_flags & 0x10 != 0;
	if constraint_set3 && matches!(sps.profile.value(), 44 | 86 | 100 | 110 | 122 | 244) {
		return 0;
	}
	max_dpb_frames(sps)
}

/// `MaxDpbFrames` (A.3.1): `Min(MaxDpbMbs / (PicWidthInMbs * FrameHeightInMbs), 16)`.
///
/// Taken from the cropped size, whose macroblocks never outnumber the coded
/// ones, so it errs deeper. An unknown level allows the deepest.
fn max_dpb_frames(sps: &kodecs_h264::SpsMetadata) -> u8 {
	let constraint_set3 = sps.constraint_flags & 0x10 != 0;
	let Ok(limits) = kodecs_h264::Limits::new(sps.profile, constraint_set3, sps.level) else {
		return MAX_DEPTH as u8;
	};
	let mbs = sps.width.div_ceil(16).max(1) * sps.height.div_ceil(16).max(1);
	(limits.max_dpb_mbs / mbs).min(MAX_DEPTH as u32) as u8
}

#[cfg(test)]
mod tests {
	use moq_mux::codec::annexb::NalIterator;

	use super::*;

	/// Every SPS NAL unit in an Annex-B fixture.
	fn sps_nals(stream: &'static [u8], codec: Codec) -> Vec<bytes::Bytes> {
		let mut buf = bytes::Bytes::from_static(stream);
		let mut nals = NalIterator::new(&mut buf);
		let mut all: Vec<_> = nals.by_ref().map(Result::unwrap).collect();
		all.extend(nals.flush().unwrap());
		all.into_iter()
			.filter(|nal| match codec {
				Codec::H264 => nal[0] & 0x1f == 7,
				_ => (nal[0] >> 1) & 0x3f == 33,
			})
			.collect()
	}

	fn fixture_depth(stream: &'static [u8]) -> usize {
		let nals = sps_nals(stream, Codec::H264);
		assert!(!nals.is_empty(), "the fixture carries no SPS");
		depth(Codec::H264, &nals[0])
	}

	/// libx264's B-pyramid declares two frames of reordering; a stream that
	/// cannot reorder, by picture order count type 2 (x264's Baseline) or by a
	/// VUI depth of 0 (the VA-API encoder's Main), declares none.
	#[test]
	fn h264_depth_follows_the_sps() {
		assert_eq!(
			fixture_depth(include_bytes!("../test_data/bframes_64x64_pattern_30f.h264")),
			2
		);
		assert_eq!(
			fixture_depth(include_bytes!("../test_data/seq_64x64_pattern_5f.h264")),
			0
		);
		assert_eq!(
			fixture_depth(include_bytes!("../test_data/main_poc0_64x64_pattern_5f.h264")),
			0
		);
	}

	/// Without a VUI depth, H.264 infers the whole decoded picture buffer, but
	/// none for an intra profile that says it codes no inter pictures.
	#[test]
	fn h264_depth_without_a_vui_is_inferred() {
		let nal = &sps_nals(
			include_bytes!("../test_data/bframes_64x64_pattern_30f.h264"),
			Codec::H264,
		)[0];
		let full = kodecs_h264::Sps::parse(nal, usize::MAX).unwrap();
		let mut sps = kodecs_h264::SpsMetadata::parse(nal, usize::MAX).unwrap();
		sps.vui = Ok(None);
		assert!(full.max_dpb_frames > 2);
		assert_eq!(h264_depth(&sps), full.max_dpb_frames, "the decoder's MaxDpbFrames");

		// A VUI that does not parse infers the same.
		sps.vui = Err(kodecs_h264::Error::Range);
		assert_eq!(h264_depth(&sps), full.max_dpb_frames);

		sps.constraint_flags |= 0x10;
		assert_eq!(h264_depth(&sps), 0, "High Intra");
	}

	/// x265's B-pyramid declares two pictures of reordering.
	#[test]
	fn h265_depth_follows_the_sps() {
		const SPS_PYRAMID: &[u8] = &[
			0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c,
			0xa0, 0x20, 0x81, 0x05, 0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80,
			0x00, 0x00, 0x0c, 0xb0, 0x0a, 0x48, 0x2f, 0x00, 0x07, 0xa1, 0x20, 0x00, 0xf4, 0x24, 0x40,
		];
		assert_eq!(depth(Codec::H265, SPS_PYRAMID), 2);
	}

	/// An SPS that does not parse reorders as deep as any stream can, rather
	/// than refusing a stream VideoToolbox may still decode.
	#[test]
	fn an_unreadable_sps_holds_the_most() {
		assert_eq!(depth(Codec::H264, &[0x67, 0x64]), MAX_DEPTH);
		assert_eq!(depth(Codec::H265, &[0x42, 0x01]), MAX_DEPTH);
	}

	fn micros(at: u64) -> Timestamp {
		Timestamp::from_micros(at).unwrap()
	}

	/// Pictures pushed in the fixture's decode order leave in presentation
	/// order, each as soon as the depth proves nothing earlier can follow.
	#[test]
	fn pictures_leave_in_presentation_order() {
		// The B-frame fixture's presentation places, in decode order.
		const PLACES: [u64; 30] = [
			0, 4, 2, 1, 3, 6, 5, 9, 7, 8, 12, 10, 11, 14, 13, 15, 19, 17, 16, 18, 23, 21, 20, 22, 24, 26, 25, 28, 27,
			29,
		];
		let mut reorder = Reorder::default();
		reorder.set_depth(2);
		let mut ready = VecDeque::new();
		for place in PLACES {
			reorder.push(micros(place), place, &mut ready);
		}
		assert_eq!(ready.len(), PLACES.len() - 2, "more held than the depth");
		reorder.drain(&mut ready);
		assert_eq!(Vec::from(ready), (0..30).collect::<Vec<_>>());
	}

	/// At depth 0 every picture leaves as it is pushed.
	#[test]
	fn no_reordering_holds_nothing() {
		let mut reorder = Reorder::default();
		let mut ready = VecDeque::new();
		for at in 0..5 {
			reorder.push(micros(at), at, &mut ready);
			assert_eq!(ready.pop_front(), Some(at));
		}
	}

	/// A shallower sequence releases what the deeper one held, still in order.
	#[test]
	fn a_shallower_depth_releases_held_pictures() {
		let mut reorder = Reorder::default();
		reorder.set_depth(2);
		let mut ready = VecDeque::new();
		reorder.push(micros(2), 2, &mut ready);
		reorder.push(micros(1), 1, &mut ready);
		assert!(ready.is_empty());
		reorder.set_depth(0);
		reorder.push(micros(3), 3, &mut ready);
		assert_eq!(Vec::from(ready), [1, 2, 3]);
	}
}

#[cfg(test)]
mod history;

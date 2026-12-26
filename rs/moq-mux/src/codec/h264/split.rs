//! H.264 Annex-B stream splitter.
//!
//! [`Split`] turns a raw H.264 Annex-B byte stream (inline SPS/PPS, published
//! as avc3 with no description) into [`crate::container::Frame`]s. It finds access-unit
//! boundaries, caches SPS/PPS and re-inserts them ahead of each keyframe so
//! every keyframe is self-contained, and stamps wall-clock timestamps when the
//! caller has none (stdin).
//!
//! It is deliberately dumb: framing and structural parsing only. It owns no
//! track, catalog, or codec config (no [`VideoConfig`](hang::catalog::VideoConfig)).
//! The importer parses the codec config out of the frames it emits.
//!
//! Length-prefixed NALU (with an avcC) is not a stream and has no splitter; wrap one access unit with `super::avc1_frame`.

use bytes::{Bytes, BytesMut};

use super::Error;
use crate::Result;
use crate::codec::annexb::{InBandCodec, NalIterator, ParameterSets, START_CODE};

/// H.264 Annex-B stream splitter: bytes in, [`Frame`](crate::container::Frame)s out.
///
/// Feed bytes via [`decode`](Self::decode) (unknown frame boundaries, e.g.
/// stdin); call [`flush`](Self::flush) to emit the final in-flight access unit.
/// SPS/PPS seen inline are cached and re-inserted ahead of each keyframe so each
/// keyframe is self-contained.
pub struct Split {
	/// Bytes carried over between calls: complete NALs are parsed out on each
	/// [`decode`](Self::decode), leaving the in-flight (final, not-yet-terminated)
	/// NAL here until the next start code arrives or [`flush`](Self::flush) drains it.
	tail: BytesMut,
	current: Avc3Frame,
	/// Retained SPS NALs from the init or latest keyframe that carried them, re-injected
	/// on bare keyframes. Replaced (not accumulated) when a keyframe presents a
	/// different set, so a mid-stream reinit drops the superseded ones.
	sps: ParameterSets,
	/// Retained PPS NALs. A keyframe may carry several (slices reference them by
	/// id); all are kept and re-injected, but a new GOP's set supersedes them.
	pps: ParameterSets,
	/// Counts changes to the retained parameter sets' contents; a keyframe repeating them is none.
	revision: u64,
	zero: Option<kio::clock::Instant>,
	pending: Vec<crate::container::Frame>,
}

/// A snapshot of [`Split`]'s retained parameter sets.
pub(crate) struct Params {
	sps: ParameterSets,
	pps: ParameterSets,
}

impl Params {
	pub(crate) fn nals(&self) -> impl Iterator<Item = &Bytes> {
		self.sps.values().chain(self.pps.values())
	}
}

#[derive(Default)]
struct Avc3Frame {
	chunks: BytesMut,
	contains_idr: bool,
	/// A recovery-point SEI was seen in this access unit: an open-GOP random
	/// access point (a non-IDR I-slice that a receiver can tune in at), which is
	/// how broadcast contribution/distribution H.264 signals random access.
	contains_recovery_point: bool,
	contains_slice: bool,
	/// A data partition A, which a partition B or C must follow, is in this access unit.
	contains_partition_a: bool,
	/// SPS NALs already inline in this access unit, so re-injection skips them.
	sps_seen: ParameterSets,
	/// PPS NALs already inline in this access unit.
	pps_seen: ParameterSets,
}

impl Default for Split {
	fn default() -> Self {
		Self::new()
	}
}

impl Split {
	/// A fresh splitter with an empty parameter-set cache.
	pub fn new() -> Self {
		Self {
			tail: BytesMut::new(),
			current: Avc3Frame::default(),
			sps: ParameterSets::new(),
			pps: ParameterSets::new(),
			revision: 0,
			zero: None,
			pending: Vec::new(),
		}
	}

	/// Consume a complete init buffer as the stream's leading bytes, and retain its parameter sets.
	///
	/// The init's sets replace the retained ones, so a reset before the first keyframe still
	/// re-injects them. Header NALs still waiting for a picture belong to the configuration this
	/// init replaces, so they are dropped. A picture the init carries stays open, so it completes
	/// with the caller's next timestamp rather than a generated one.
	pub(crate) fn initialize(&mut self, data: &[u8]) -> Result<Vec<crate::container::Frame>> {
		let pts = self.pts(None)?;
		// The init's leading start code ends any NAL still in flight.
		self.end_tail(pts)?;
		if !self.current.contains_slice {
			self.current = Avc3Frame::default();
		}
		let mut frames = self.decode(data, pts)?;
		// The init is complete, so its final NAL ends with it.
		self.end_tail(pts)?;
		frames.append(&mut self.pending);
		if InBandCodec::H264
			.adopt_init(data, &mut [&mut self.sps, &mut self.pps])
			.inspect_err(|_| self.current = Avc3Frame::default())?
		{
			self.revision += 1;
		}
		Ok(frames)
	}

	/// Decode the buffered final NAL, which the caller says is complete, without closing its access unit.
	fn end_tail(&mut self, pts: moq_net::Timestamp) -> Result<()> {
		if let Some(nal) = NalIterator::new(&mut self.tail).flush()? {
			self.decode_nal(nal, pts)?;
		}
		self.tail.clear();
		Ok(())
	}

	/// Decode a buffer where frame boundaries are unknown, returning the access
	/// units it can complete. The leading start code of the *next* access unit is
	/// what signals the previous one is complete, so the final NAL of the in-flight
	/// access unit stays buffered until the next call (or [`flush`](Self::flush)).
	/// The buffer is fully consumed.
	pub fn decode(
		&mut self,
		data: &[u8],
		pts: impl Into<Option<moq_net::Timestamp>>,
	) -> Result<Vec<crate::container::Frame>> {
		let pts = self.pts(pts.into())?;
		self.tail.extend_from_slice(data);
		// Iterate complete NALs out of `tail`, leaving the trailing (in-flight) NAL
		// (with its start code) buffered for the next call or `flush`.
		let nals = NalIterator::new(&mut self.tail);
		let mut parsed = Vec::new();
		for nal in nals {
			parsed.push(nal?);
		}
		for nal in parsed {
			self.decode_nal(nal, pts)?;
		}
		Ok(std::mem::take(&mut self.pending))
	}

	/// Emit the in-flight access unit, if any. Call after the last
	/// [`decode`](Self::decode) when a caller handed over a complete access unit
	/// (or at end of stream) so the final NAL isn't left buffered.
	pub fn flush(&mut self, pts: impl Into<Option<moq_net::Timestamp>>) -> Result<Vec<crate::container::Frame>> {
		let pts = self.pts(pts.into())?;
		self.end_tail(pts)?;
		self.maybe_start_frame(pts)?;
		Ok(std::mem::take(&mut self.pending))
	}

	fn decode_nal(&mut self, nal: Bytes, pts: moq_net::Timestamp) -> Result<()> {
		let header = nal.first().ok_or(Error::NalTooShort)?;
		let forbidden_zero_bit = (header >> 7) & 1;
		if forbidden_zero_bit != 0 {
			return Err(Error::ForbiddenZeroBit.into());
		}

		let nal_unit_type = header & 0b11111;
		let nal_type = Avc3NalType::try_from(nal_unit_type).ok();

		match nal_type {
			Some(Avc3NalType::Sps) => {
				self.maybe_start_frame(pts)?;
				// Track only what this AU carries; the retained set is reconciled at
				// the keyframe so a new GOP's set replaces (not accumulates onto) it.
				InBandCodec::H264.insert_parameter_set(&mut self.current.sps_seen, &nal)?;
			}
			Some(Avc3NalType::Pps) => {
				self.maybe_start_frame(pts)?;
				InBandCodec::H264.insert_parameter_set(&mut self.current.pps_seen, &nal)?;
			}
			Some(Avc3NalType::Aud) => {
				self.maybe_start_frame(pts)?;
			}
			Some(Avc3NalType::Sei) => {
				self.maybe_start_frame(pts)?;
				// SEI precedes the slice in an access unit, so a recovery-point
				// message here flags the coming I-slice as a random access point.
				if sei_has_recovery_point(&nal) {
					self.current.contains_recovery_point = true;
				}
			}
			Some(Avc3NalType::IdrSlice) => {
				// first_mb_in_slice == 0 (ue(v), so the byte-after-header high bit is set)
				// marks the first slice of a new picture: close any access unit still open.
				// A bare IDR arriving right after a delta picture in the same chunk would
				// otherwise fold both into one frame and mis-flag it a keyframe.
				if nal.get(1).ok_or(Error::NalTooShort)? & 0x80 != 0 {
					self.maybe_start_frame(pts)?;
				}
				// Adopt this keyframe's inline set (dropping any the new GOP no longer
				// uses), or re-inject the retained set if the keyframe carried none.
				self.reconcile_params()?;
				self.current.contains_idr = true;
				self.current.contains_slice = true;
			}
			// Partitions B and C open with slice_id, not first_mb_in_slice, and always follow the
			// partition A carrying their slice header (7.4.1.2.4), so they never open a picture.
			// One whose partition A was lost has no picture to join, so it is dropped.
			Some(Avc3NalType::DataPartitionB) | Some(Avc3NalType::DataPartitionC) => {
				if !self.current.contains_partition_a {
					return Ok(());
				}
			}
			Some(Avc3NalType::NonIdrSlice) | Some(Avc3NalType::DataPartitionA) => {
				if nal.get(1).ok_or(Error::NalTooShort)? & 0x80 != 0 {
					self.maybe_start_frame(pts)?;
				}
				if nal_type == Some(Avc3NalType::DataPartitionA) {
					self.current.contains_partition_a = true;
				}
				// The first slice of a recovery-point access unit is an open-GOP
				// keyframe: reconcile parameter sets so it is self-contained, the
				// same way an IDR does. `contains_slice` is still false here on the
				// AU's first slice, so this runs once per access unit.
				if self.current.contains_recovery_point && !self.current.contains_slice {
					self.reconcile_params()?;
				}
				self.current.contains_slice = true;
			}
			_ => {}
		}

		tracing::trace!(kind = ?nal_type, "parsed NAL");

		self.current.chunks.extend_from_slice(&START_CODE);
		self.current.chunks.extend_from_slice(&nal);
		Ok(())
	}

	/// Adopt the access unit's inline parameter sets as the retained set, or
	/// re-inject the retained set when the keyframe carried none, so every
	/// keyframe (IDR or open-GOP recovery point) is self-contained.
	fn reconcile_params(&mut self) -> Result<()> {
		if crate::codec::annexb::reconcile_keyframe_params(
			InBandCodec::H264,
			&mut self.current.chunks,
			&mut [&mut self.sps, &mut self.pps],
			&mut [&mut self.current.sps_seen, &mut self.current.pps_seen],
		)
		// A refused picture is dropped, or the next one would carry its sets.
		.inspect_err(|_| self.current = Avc3Frame::default())?
		{
			self.revision += 1;
		}
		Ok(())
	}

	fn maybe_start_frame(&mut self, pts: moq_net::Timestamp) -> Result<()> {
		if !self.current.contains_slice {
			return Ok(());
		}
		let payload = std::mem::take(&mut self.current.chunks).freeze();
		// A clean IDR or an open-GOP recovery point both mark a tune-in point.
		let keyframe = self.current.contains_idr || self.current.contains_recovery_point;
		self.current.contains_idr = false;
		self.current.contains_recovery_point = false;
		self.current.contains_slice = false;
		self.current.contains_partition_a = false;
		self.current.sps_seen.clear();
		self.current.pps_seen.clear();

		self.pending.push(crate::container::Frame {
			timestamp: pts,
			decode: None,
			payload,
			keyframe,
			duration: None,
		});
		Ok(())
	}

	/// Drop any in-flight access unit, and any frame completed but not yet returned.
	///
	/// The retained parameter sets, including those supplied by the init, survive.
	pub fn reset(&mut self) {
		self.current = Avc3Frame::default();
		self.tail.clear();
		self.pending.clear();
	}

	/// Which contents the retained parameter sets hold: equal revisions hold equal [`params`](Self::params).
	pub(crate) fn revision(&self) -> u64 {
		self.revision
	}

	/// The retained parameter sets, which bootstrap a reset picture clock.
	pub(crate) fn params(&self) -> Params {
		Params {
			sps: self.sps.clone(),
			pps: self.pps.clone(),
		}
	}

	fn pts(&mut self, hint: Option<moq_net::Timestamp>) -> Result<moq_net::Timestamp> {
		if let Some(pts) = hint {
			return Ok(pts);
		}
		let zero = self.zero.get_or_insert_with(kio::clock::Instant::now);
		Ok(moq_net::Timestamp::from_micros(zero.elapsed().as_micros() as u64)?)
	}
}

/// True if an SEI NAL carries a well-formed recovery-point message (payload type 6), the
/// open-GOP random-access marker. The NAL header byte precedes the SEI RBSP.
fn sei_has_recovery_point(nal: &[u8]) -> bool {
	const SEI_RECOVERY_POINT: u32 = 6;

	let Some(rbsp) = crate::codec::annexb::rbsp_bytes(nal, 1) else {
		return false;
	};
	crate::codec::annexb::sei_messages(&rbsp)
		.filter(|&(kind, _)| kind == SEI_RECOVERY_POINT)
		.any(|(_, payload)| {
			// recovery_frame_cnt, then exact_match_flag, broken_link_flag, and
			// changing_slice_group_idc (D.1.8). Data after them is a payload extension, which a
			// later spec revision may define.
			kodecs_h264::BitReader::new(payload).is_ok_and(|mut r| r.read_ue().and_then(|_| r.read_bits(4)).is_ok())
		})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Avc3NalType {
	Unspecified = 0,
	NonIdrSlice = 1,
	DataPartitionA = 2,
	DataPartitionB = 3,
	DataPartitionC = 4,
	IdrSlice = 5,
	Sei = 6,
	Sps = 7,
	Pps = 8,
	Aud = 9,
	EndOfSeq = 10,
	EndOfStream = 11,
	Filler = 12,
	SpsExt = 13,
	Prefix = 14,
	SubsetSps = 15,
	DepthParameterSet = 16,
}

impl TryFrom<u8> for Avc3NalType {
	type Error = ();

	fn try_from(value: u8) -> std::result::Result<Self, Self::Error> {
		Ok(match value {
			0 => Self::Unspecified,
			1 => Self::NonIdrSlice,
			2 => Self::DataPartitionA,
			3 => Self::DataPartitionB,
			4 => Self::DataPartitionC,
			5 => Self::IdrSlice,
			6 => Self::Sei,
			7 => Self::Sps,
			8 => Self::Pps,
			9 => Self::Aud,
			10 => Self::EndOfSeq,
			11 => Self::EndOfStream,
			12 => Self::Filler,
			13 => Self::SpsExt,
			14 => Self::Prefix,
			15 => Self::SubsetSps,
			16 => Self::DepthParameterSet,
			_ => return Err(()),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const SC4: &[u8] = &[0, 0, 0, 1];

	fn annexb(nals: &[&[u8]]) -> BytesMut {
		let mut buf = BytesMut::new();
		for nal in nals {
			buf.extend_from_slice(SC4);
			buf.extend_from_slice(nal);
		}
		buf
	}

	fn ts() -> moq_net::Timestamp {
		moq_net::Timestamp::from_micros(0).unwrap()
	}

	/// Decode one complete access unit handed over as a single buffer: `decode`
	/// buffers it, `flush` emits it.
	fn decode_one(split: &mut Split, buf: &mut BytesMut, pts: moq_net::Timestamp) -> Vec<crate::container::Frame> {
		let mut frames = split.decode(buf, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		frames
	}

	/// A keyframe access unit fed as one buffer emits one self-contained frame:
	/// SPS+PPS are packaged ahead of the IDR slice and `keyframe` is set.
	#[tokio::test(start_paused = true)]
	async fn decode_packages_keyframe() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];

		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[sps, pps, idr]), ts());

		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe);
		// The payload carries SPS, PPS, then the IDR slice (each start-code prefixed).
		assert_eq!(&frames[0].payload[..SC4.len()], SC4);
		assert!(frames[0].payload.windows(sps.len()).any(|w| w == sps));
		assert!(frames[0].payload.windows(idr.len()).any(|w| w == idr));
	}

	/// Parameter sets fed up front (as the leading stream bytes) are cached and
	/// re-inserted ahead of a later bare IDR, so the keyframe is self-contained
	/// even when the stream never repeats its parameter sets inline.
	#[tokio::test(start_paused = true)]
	async fn params_then_bare_keyframe_self_contained() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];

		let mut split = Split::new();
		// The leading SPS/PPS carry no slice, so they complete no frame yet.
		assert!(split.decode(&annexb(&[sps, pps]), ts()).unwrap().is_empty());

		let frames = decode_one(&mut split, &mut annexb(&[idr]), ts());
		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe);
		assert!(frames[0].payload.windows(sps.len()).any(|w| w == sps));
		assert!(frames[0].payload.windows(pps.len()).any(|w| w == pps));
	}

	/// Data partitions B and C open with slice_id, so slice_id 0 sets the bit first_mb_in_slice 0
	/// would: they still belong to the picture their partition A began.
	#[tokio::test(start_paused = true)]
	async fn data_partitions_b_and_c_stay_with_their_picture() {
		let a: &[u8] = &[0x62, 0x80, 0x11];
		let b: &[u8] = &[0x63, 0x80, 0x22];
		let c: &[u8] = &[0x64, 0x80, 0x33];
		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[a, b, c, a, b, c]), ts());
		assert_eq!(frames.len(), 2);
		for frame in &frames {
			assert_eq!(frame.payload, annexb(&[a, b, c]));
		}
	}

	/// A partition B or C whose partition A was lost joins neither the picture before it nor the
	/// one after.
	#[tokio::test(start_paused = true)]
	async fn orphaned_data_partitions_are_dropped() {
		let p: &[u8] = &[0x41, 0x80, 0x01];
		let a: &[u8] = &[0x62, 0x80, 0x11];
		let b: &[u8] = &[0x63, 0x80, 0x22];
		let c: &[u8] = &[0x64, 0x80, 0x33];
		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[p, b, c, a, b, c, c]), ts());
		assert_eq!(frames.len(), 2);
		assert_eq!(frames[0].payload, annexb(&[p]));
		assert_eq!(frames[1].payload, annexb(&[a, b, c, c]));

		// Behind a partitioned picture, orphans are told apart only once the next AU has opened
		// (here by an AUD); before that, its partition A is the one they follow.
		let aud: &[u8] = &[0x09, 0xf0];
		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[a, b, c, aud, b, c, a, b, c]), ts());
		assert_eq!(frames.len(), 2);
		assert_eq!(frames[0].payload, annexb(&[a, b, c]));
		assert_eq!(frames[1].payload, annexb(&[aud, a, b, c]));
	}

	/// Only a change to the retained sets' contents advances the revision: a keyframe repeating
	/// them does not, so a reader keyed on it sees each distinct snapshot once.
	#[tokio::test(start_paused = true)]
	async fn revision_counts_retained_set_changes() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let other: &[u8] = &[0x68, 0xce, 0x3c, 0x40];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
		let mut split = Split::new();
		assert_eq!(split.revision(), 0);
		decode_one(&mut split, &mut annexb(&[sps, pps, idr]), ts());
		assert_eq!(split.revision(), 1);
		decode_one(&mut split, &mut annexb(&[sps, pps, idr]), ts());
		decode_one(&mut split, &mut annexb(&[idr]), ts());
		decode_one(&mut split, &mut annexb(&[pps, idr]), ts());
		assert_eq!(split.revision(), 1, "repeated sets change nothing");
		decode_one(&mut split, &mut annexb(&[other, idr]), ts());
		assert_eq!(split.revision(), 2);
		split.initialize(&annexb(&[sps, other])).unwrap();
		assert_eq!(split.revision(), 2);
		split.initialize(&annexb(&[sps, pps])).unwrap();
		assert_eq!(split.revision(), 3);
	}

	/// In streaming mode an access unit completes only once the next one begins
	/// (a slice with first_mb_in_slice set). A keyframe AU followed by a P-slice
	/// of the next AU completes the keyframe; the P-slice's own AU stays buffered
	/// until `flush`.
	#[tokio::test(start_paused = true)]
	async fn decode_emits_on_next_boundary() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
		// P-slice with first_mb_in_slice (byte 1 high bit) set, opening a new AU.
		let pslice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];
		// A trailing AUD so the P-slice is a *complete* NAL (it has a following
		// start code), letting the keyframe boundary be detected during decode.
		let aud: &[u8] = &[0x09, 0x10];

		let mut split = Split::new();
		let frames = split.decode(&annexb(&[sps, pps, idr, pslice, aud]), ts()).unwrap();
		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe);

		// Flushing closes the buffered P-slice AU (the AUD rides along with it).
		let tail = split.flush(ts()).unwrap();
		assert_eq!(tail.len(), 1);
		assert!(!tail[0].keyframe);
	}

	#[tokio::test(start_paused = true)]
	async fn reset_keeps_headers_but_discards_pictures_and_queued_frames() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
		let delta: &[u8] = &[0x61, 0xe0, 0x12, 0x34];
		let aud: &[u8] = &[0x09, 0x10];
		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[sps, pps])).unwrap().is_empty());
		// The last NAL may instead be an incomplete slice: it must not survive.
		assert!(split.decode(&annexb(&[&[0x61]]), ts()).unwrap().is_empty());
		split.reset();
		let next = moq_net::Timestamp::from_micros(1_000).unwrap();
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].payload, annexb(&[sps, pps, idr]));
		assert_eq!(frames[0].timestamp, next);

		// After the first picture, even a slice-less prefix belongs to the discarded AU.
		assert!(decode_one(&mut split, &mut annexb(&[sps, pps, aud]), ts()).is_empty());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].payload, annexb(&[sps, pps, idr]));

		// The delta queues the preceding IDR, then an invalid NAL fails decode.
		assert!(split.decode(&annexb(&[idr, delta, &[0x80], aud]), ts()).is_err());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 1, "neither the queued IDR nor the partial delta survives");
		assert_eq!(frames[0].payload, annexb(&[sps, pps, idr]));
		assert!(frames[0].keyframe);
		assert_eq!(frames[0].timestamp, next);
	}

	#[tokio::test(start_paused = true)]
	async fn reset_discards_damaged_prefix_before_first_picture() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let aud: &[u8] = &[0x09, 0x10];
		let delta: &[u8] = &[0x61, 0xe0, 0x12, 0x34];
		let mut split = Split::new();
		assert!(
			split
				.decode(&annexb(&[aud, sps, pps, RECOVERY_SEI, &[0x80], aud]), ts())
				.is_err()
		);
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[aud, delta]), ts());
		assert_eq!(frames.len(), 1);
		assert!(
			!frames[0].keyframe,
			"a damaged recovery point cannot mark the next picture"
		);
		assert_eq!(frames[0].payload, annexb(&[aud, delta]));
	}

	/// A picture inside the init completes with the caller's next timestamp rather than a
	/// generated one, and a later init replaces the retained sets rather than adding to them.
	#[tokio::test(start_paused = true)]
	async fn initialize_keeps_framing_and_replaces_retained_sets() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps0: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let pps1: &[u8] = &[0x68, 0x4e, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
		let next = moq_net::Timestamp::from_micros(5_000).unwrap();

		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[sps, pps0, idr])).unwrap().is_empty());
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 2);
		assert_eq!(frames[0].payload, annexb(&[sps, pps0, idr]));
		assert_eq!(frames[0].timestamp, next);

		// Without a reset, the open unit drops the superseded init's headers too.
		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[sps, pps0, pps1])).unwrap().is_empty());
		assert!(split.initialize(&annexb(&[sps, pps0])).unwrap().is_empty());
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(
			frames[0].payload,
			annexb(&[sps, pps0, idr]),
			"the superseded PPS is not sent"
		);
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(
			frames[0].payload,
			annexb(&[sps, pps0, idr]),
			"the superseded PPS is not retained"
		);

		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[sps, pps0, pps1])).unwrap().is_empty());
		assert!(split.initialize(&annexb(&[sps, pps0])).unwrap().is_empty());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[idr]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(
			frames[0].payload,
			annexb(&[sps, pps0, idr]),
			"the superseded PPS is dropped"
		);
	}

	/// A source that defines two PPS once, then sends a bare IDR (no inline
	/// parameter sets): both cached PPS must be re-injected on the keyframe, not
	/// just the last one. Regression for the multi-PPS collapse.
	#[tokio::test(start_paused = true)]
	async fn reinjects_all_cached_pps_on_keyframe() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps0: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let pps1: &[u8] = &[0x68, 0x4e, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];

		let mut split = Split::new();
		// First AU defines both PPS inline.
		let first = decode_one(&mut split, &mut annexb(&[sps, pps0, pps1, idr]), ts());
		assert_eq!(first.len(), 1);
		assert!(first[0].keyframe);

		// Second AU is a bare IDR: the splitter re-injects SPS + both PPS in order.
		let second = decode_one(&mut split, &mut annexb(&[idr]), ts());
		assert_eq!(second.len(), 1);
		assert!(second[0].keyframe);
		assert_eq!(
			second[0].payload.as_ref(),
			annexb(&[sps, pps0, pps1, idr]).freeze().as_ref()
		);
	}

	/// A bare IDR arriving right after a delta picture in the same decode chunk must
	/// open its own access unit, not fold into the delta's frame. Without closing the
	/// open slice on the IDR's first slice, the two AUs merge and the result is
	/// mis-flagged as a keyframe.
	#[tokio::test(start_paused = true)]
	async fn bare_idr_after_delta_splits() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];
		// P-slice with first_mb_in_slice set (byte 1 high bit), opening a new AU.
		let pslice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];
		// A trailing AUD so the bare IDR is a *complete* NAL during decode.
		let aud: &[u8] = &[0x09, 0x10];

		let mut split = Split::new();
		// One chunk: keyframe, a delta picture, then a bare IDR (no inline params).
		let frames = split.decode(&annexb(&[sps, pps, idr, pslice, idr, aud]), ts()).unwrap();

		// The keyframe and the delta both completed; the second IDR's AU is still buffered.
		assert_eq!(frames.len(), 2);
		assert!(frames[0].keyframe, "first AU is the keyframe");
		assert!(!frames[1].keyframe, "the delta picture must not be flagged a keyframe");
		// The delta frame holds only its own slice, not a merged keyframe.
		assert_eq!(frames[1].payload.as_ref(), annexb(&[pslice]).freeze().as_ref());

		// Flushing closes the bare IDR as its own self-contained keyframe (params
		// re-injected). The trailing AUD opens a fresh slice-less AU that is dropped.
		let tail = split.flush(ts()).unwrap();
		assert_eq!(tail.len(), 1);
		assert!(tail[0].keyframe);
		assert_eq!(tail[0].payload.as_ref(), annexb(&[sps, pps, idr]).freeze().as_ref());
	}

	/// A recovery-point SEI (payload type 6, size 1): `recovery_frame_cnt == 0`, clear flags,
	/// and payload alignment in `0x84`, then the RBSP stop bit.
	const RECOVERY_SEI: &[u8] = &[0x06, 0x06, 0x01, 0x84, 0x80];

	/// Open-GOP broadcast H.264: the random-access point is a non-IDR I-slice
	/// flagged by a recovery-point SEI, not an IDR. The splitter must still flag
	/// it a keyframe and package the inline parameter sets ahead of it.
	#[tokio::test(start_paused = true)]
	async fn recovery_point_islice_is_keyframe() {
		let aud: &[u8] = &[0x09, 0x10];
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		// Non-IDR slice (type 1), first_mb_in_slice == 0: the recovery I-slice.
		let islice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];

		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[aud, RECOVERY_SEI, sps, pps, islice]), ts());

		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe, "recovery-point I-slice AU must be a keyframe");
		assert!(frames[0].payload.windows(sps.len()).any(|w| w == sps));
		assert!(frames[0].payload.windows(islice.len()).any(|w| w == islice));
	}

	/// A later bare recovery-point AU (no inline parameter sets) re-injects the
	/// cached SPS/PPS, exactly like a bare IDR, so tune-in there stays decodable.
	#[tokio::test(start_paused = true)]
	async fn bare_recovery_point_reinjects_params() {
		let aud: &[u8] = &[0x09, 0x10];
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let islice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];

		let mut split = Split::new();
		// First open-GOP AU carries parameter sets inline, seeding the cache.
		let first = decode_one(&mut split, &mut annexb(&[aud, RECOVERY_SEI, sps, pps, islice]), ts());
		assert_eq!(first.len(), 1);
		assert!(first[0].keyframe);

		// A later bare recovery-point AU re-injects SPS+PPS ahead of the I-slice.
		let second = decode_one(&mut split, &mut annexb(&[aud, RECOVERY_SEI, islice]), ts());
		assert_eq!(second.len(), 1);
		assert!(second[0].keyframe);
		assert_eq!(
			second[0].payload.as_ref(),
			annexb(&[aud, RECOVERY_SEI, sps, pps, islice]).freeze().as_ref()
		);
	}

	/// A recovery point after a payload larger than 1 MiB is still found.
	#[test]
	fn recovery_point_after_a_large_payload() {
		let size = (1 << 20) + 1;
		let mut sei = vec![0x06, 0x05]; // user_data_unregistered
		sei.extend(std::iter::repeat_n(0xff, size / 255));
		sei.push((size % 255) as u8);
		sei.extend(std::iter::repeat_n(0x01, size));
		sei.extend_from_slice(&RECOVERY_SEI[1..]);
		assert!(sei_has_recovery_point(&sei));
		assert!(!sei_has_recovery_point(&sei[..sei.len() - RECOVERY_SEI.len() + 1]));
	}

	/// A type-6 SEI without the recovery-point fields is not a random-access marker.
	#[test]
	fn malformed_recovery_point_is_ignored() {
		// Empty payload, then a payload cut off inside `recovery_frame_cnt`.
		assert!(!sei_has_recovery_point(&[0x06, 0x06, 0x00, 0x80]));
		assert!(!sei_has_recovery_point(&[0x06, 0x06, 0x01, 0x00, 0x80]));
		// A malformed message before a valid one doesn't hide it.
		assert!(sei_has_recovery_point(&[0x06, 0x06, 0x00, 0x06, 0x01, 0x84, 0x80]));
	}

	/// An empty recovery-point SEI before a non-IDR slice leaves that slice a delta frame.
	#[tokio::test(start_paused = true)]
	async fn empty_recovery_point_slice_is_delta() {
		let aud: &[u8] = &[0x09, 0x10];
		let sei: &[u8] = &[0x06, 0x06, 0x00, 0x80];
		let pslice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];

		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[aud, sei, pslice]), ts());

		assert_eq!(frames.len(), 1);
		assert!(
			!frames[0].keyframe,
			"an empty recovery-point SEI must not flag a keyframe"
		);
	}

	/// An access unit whose SEI is not a recovery point (e.g. pic_timing) stays a
	/// delta frame: only recovery-point SEIs mark open-GOP random access.
	#[tokio::test(start_paused = true)]
	async fn non_recovery_sei_slice_is_delta() {
		let aud: &[u8] = &[0x09, 0x10];
		// SEI payload type 1 (pic_timing), not a recovery point.
		let sei: &[u8] = &[0x06, 0x01, 0x01, 0x00, 0x80];
		let pslice: &[u8] = &[0x61, 0xe0, 0x12, 0x34];

		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[aud, sei, pslice]), ts());

		assert_eq!(frames.len(), 1);
		assert!(!frames[0].keyframe, "a non-recovery SEI must not flag a keyframe");
	}

	/// A parameter set that redefines an id replaces the earlier one, as in a decoder, so a
	/// bare keyframe re-injects one set per id. A changed SPS for the same id still reinits.
	#[tokio::test(start_paused = true)]
	async fn redefined_ids_replace_rather_than_accumulate() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		// The same id 0, at level 4.0 instead of 3.1.
		let sps_b: &[u8] = &[0x67, 0x42, 0xc0, 0x28, 0xde];
		let pps_a: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let pps_b: &[u8] = &[0x68, 0xce, 0x38, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];

		let mut split = Split::new();
		let first = decode_one(&mut split, &mut annexb(&[sps, pps_a, pps_b, idr]), ts());
		assert_eq!(first[0].payload.as_ref(), annexb(&[sps, pps_a, pps_b, idr]).as_ref());
		let bare = decode_one(&mut split, &mut annexb(&[idr]), ts());
		assert_eq!(bare[0].payload.as_ref(), annexb(&[sps, pps_b, idr]).as_ref());

		let _ = decode_one(&mut split, &mut annexb(&[sps_b, idr]), ts());
		let bare = decode_one(&mut split, &mut annexb(&[idr]), ts());
		assert_eq!(bare[0].payload.as_ref(), annexb(&[sps_b, pps_b, idr]).as_ref());
	}

	/// A keyframe that presents a smaller parameter set than a prior one reinits
	/// the retained set: the dropped PPS must not be re-injected on later bare
	/// keyframes.
	#[tokio::test(start_paused = true)]
	async fn reinit_drops_superseded_pps_on_keyframe() {
		let sps: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
		let pps0: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
		let pps1: &[u8] = &[0x68, 0x4e, 0x3c, 0x80];
		let idr: &[u8] = &[0x65, 0x88, 0x84, 0x21];

		let mut split = Split::new();
		// GOP 1 defines both PPS; GOP 2 redefines with only PPS 0; GOP 3 is a bare
		// IDR that must re-inject the reduced set, not the dropped PPS 1.
		let _ = decode_one(&mut split, &mut annexb(&[sps, pps0, pps1, idr]), ts());
		let _ = decode_one(&mut split, &mut annexb(&[sps, pps0, idr]), ts());
		let third = decode_one(&mut split, &mut annexb(&[idr]), ts());

		assert_eq!(third.len(), 1);
		assert!(third[0].keyframe);
		assert_eq!(third[0].payload.as_ref(), annexb(&[sps, pps0, idr]).freeze().as_ref());
	}
}

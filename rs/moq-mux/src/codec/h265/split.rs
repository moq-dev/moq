//! H.265 Annex-B stream splitter.
//!
//! The H.265 analogue of [`crate::codec::h264::Split`]: turns a raw Annex-B byte
//! stream (inline VPS/SPS/PPS) into [`crate::container::Frame`]s. It finds
//! access-unit boundaries, caches VPS/SPS/PPS and re-inserts them ahead of each
//! keyframe so every keyframe is self-contained, and stamps wall-clock
//! timestamps when the caller has none (stdin). It owns no track, catalog, or
//! codec config. The importer parses the codec config out of the frames it
//! emits.

use bytes::{Bytes, BytesMut};

use super::{Error, NalType};
use crate::Result;
use crate::codec::annexb::{InBandCodec, NalIterator, ParameterSets, START_CODE};

/// H.265 Annex-B stream splitter: bytes in, [`Frame`](crate::container::Frame)s out.
///
/// Feed bytes via [`decode`](Self::decode) (unknown frame boundaries, e.g.
/// stdin); call [`flush`](Self::flush) to emit the final in-flight access unit.
/// VPS/SPS/PPS seen inline are cached and re-inserted ahead of each keyframe so
/// each keyframe is self-contained.
pub struct Split {
	/// Bytes carried over between calls: complete NALs are parsed out on each
	/// [`decode`](Self::decode), leaving the in-flight (final, not-yet-terminated)
	/// NAL here until the next start code arrives or [`flush`](Self::flush) drains it.
	tail: BytesMut,
	current: Au,
	/// Retained VPS NALs from the init or latest keyframe that carried them, re-injected
	/// on bare keyframes. Replaced (not accumulated) when a keyframe presents a
	/// different set, so a mid-stream reinit drops the superseded ones.
	vps: ParameterSets,
	/// Retained SPS NALs. See [`vps`](Self::vps).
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
	vps: ParameterSets,
	sps: ParameterSets,
	pps: ParameterSets,
}

impl Params {
	pub(crate) fn nals(&self) -> impl Iterator<Item = &Bytes> {
		self.vps.values().chain(self.sps.values()).chain(self.pps.values())
	}
}

#[derive(Default)]
struct Au {
	chunks: BytesMut,
	contains_idr: bool,
	contains_slice: bool,
	/// VPS NALs already inline in this access unit, so re-injection skips them.
	vps_seen: ParameterSets,
	/// SPS NALs already inline in this access unit.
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
			current: Au::default(),
			vps: ParameterSets::new(),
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
			self.current = Au::default();
		}
		let mut frames = self.decode(data, pts)?;
		// The init is complete, so its final NAL ends with it.
		self.end_tail(pts)?;
		frames.append(&mut self.pending);
		if InBandCodec::H265
			.adopt_init(data, &mut [&mut self.vps, &mut self.sps, &mut self.pps])
			.inspect_err(|_| self.current = Au::default())?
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

	/// Decode a single NAL unit from its header's nal_unit_type and nuh_layer_id.
	///
	/// Only base-layer NAL units (`nuh_layer_id` 0) open an access unit (H.265 F.7.4.2.4.4):
	/// a layered stream (MV-HEVC, SHVC) carries each enhancement picture, and the parameter
	/// sets and SEI before it, inside its base picture's access unit, so they never close it.
	fn decode_nal(&mut self, nal: Bytes, pts: moq_net::Timestamp) -> Result<()> {
		if nal.len() < 2 {
			return Err(Error::NalTooShort.into());
		}
		// u16 header: [forbidden_zero_bit(1) | nal_unit_type(6) | nuh_layer_id(6) | nuh_temporal_id_plus1(3)]
		let header = nal.first().ok_or(Error::NalTooShort)?;
		if (header >> 7) & 1 != 0 {
			return Err(Error::ForbiddenZeroBit.into());
		}

		let nal_type = NalType::of(*header);
		let base = super::is_base_layer(&nal);

		match nal_type {
			NalType::VPS => {
				self.maybe_open(base, pts)?;
				InBandCodec::H265.insert_parameter_set(&mut self.current.vps_seen, &nal)?;
			}
			NalType::SPS => {
				self.maybe_open(base, pts)?;
				InBandCodec::H265.insert_parameter_set(&mut self.current.sps_seen, &nal)?;
			}
			NalType::PPS => {
				self.maybe_open(base, pts)?;
				InBandCodec::H265.insert_parameter_set(&mut self.current.pps_seen, &nal)?;
			}
			// Access-unit openers: each precedes the next picture's VCL data, so any
			// unit still open belongs to the previous picture and is emitted here.
			NalType::AUD | NalType::PREFIX_SEI => {
				self.maybe_open(base, pts)?;
			}
			// Suffix SEI trails the picture it describes, so it stays on the open
			// access unit. Closing here would hand it to the next picture, and at end
			// of stream would drop it: `flush` closes the unit it was moved out of,
			// then finds no slice in the one holding it.
			NalType::SUFFIX_SEI => {}
			// Keyframe containing slices. Only the base picture makes the access unit a
			// keyframe; an enhancement-layer IRAP picture rides along with it.
			nal_type if nal_type.is_irap() && base => {
				// first_slice_segment_in_pic_flag (bit 7 of the third byte, after the
				// 2-byte header) marks the first slice of a new picture: close any access
				// unit still open. A bare IDR arriving right after a delta picture in the
				// same chunk would otherwise fold both into one frame and mis-flag it a keyframe.
				if nal.get(2).ok_or(Error::NalTooShort)? & 0x80 != 0 {
					self.maybe_start_frame(pts)?;
				}
				self.current.contains_idr = true;
				self.current.contains_slice = true;
			}
			// All other slice types, TRAIL_N through RASL_R (both N and R variants), and an
			// enhancement layer's IRAP slices.
			nal_type if nal_type.is_irap() || matches!(nal_type, NalType(0..=9)) => {
				// Check first_slice_segment_in_pic_flag (bit 7 of third byte, after 2-byte header).
				if nal.get(2).ok_or(Error::NalTooShort)? & 0x80 != 0 {
					self.maybe_open(base, pts)?;
				}
				self.current.contains_slice = true;
			}
			_ => {}
		}

		// Replace the original start code with a canonical 4-byte start code (marginally
		// easier for downstream players, e.g. MSE).
		self.current.chunks.extend_from_slice(&START_CODE);
		self.current.chunks.extend_from_slice(&nal);

		Ok(())
	}

	/// Close the open access unit before a NAL unit that opens the next one, which only a
	/// base-layer NAL unit does.
	fn maybe_open(&mut self, base: bool, pts: moq_net::Timestamp) -> Result<()> {
		if base { self.maybe_start_frame(pts) } else { Ok(()) }
	}

	fn maybe_start_frame(&mut self, pts: moq_net::Timestamp) -> Result<()> {
		if !self.current.contains_slice {
			return Ok(());
		}

		let keyframe = self.current.contains_idr;
		if keyframe {
			// Adopt this keyframe's inline sets (dropping any the new GOP no longer uses), or
			// re-inject the retained ones it lacks. Run on the whole access unit, since a
			// layered one may carry an enhancement layer's sets after the base slice.
			if crate::codec::annexb::reconcile_keyframe_params(
				InBandCodec::H265,
				&mut self.current.chunks,
				&mut [&mut self.vps, &mut self.sps, &mut self.pps],
				&mut [
					&mut self.current.vps_seen,
					&mut self.current.sps_seen,
					&mut self.current.pps_seen,
				],
			)
			// A refused picture is dropped, or the next call would emit it.
			.inspect_err(|_| self.current = Au::default())?
			{
				self.revision += 1;
			}
		}
		let payload = std::mem::take(&mut self.current.chunks).freeze();
		self.current.contains_idr = false;
		self.current.contains_slice = false;
		self.current.vps_seen.clear();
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
		self.current = Au::default();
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
			vps: self.vps.clone(),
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

#[cfg(test)]
mod tests {
	use super::*;

	const SC4: &[u8] = &[0, 0, 0, 1];

	// Real x265 parameter sets: the splitter keys each by the id it defines. Their PPS has id 0.
	use crate::codec::h265::fixtures::{PPS, SPS, VPS};
	// HEVC NAL headers: byte0 = nal_unit_type << 1 (forbidden bit 0, layer id 0).
	const IDR: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // type 19 (IdrWRadl)
	// TrailR (type 1) with first_slice_segment_in_pic_flag set (byte 2 high bit).
	const TRAIL: &[u8] = &[0x02, 0x01, 0x80, 0x33];
	const AUD: &[u8] = &[0x46, 0x01, 0x50]; // type 35
	const PREFIX_SEI: &[u8] = &[0x4e, 0x01, 0x01, 0x04, 0x80]; // type 39
	const SUFFIX_SEI: &[u8] = &[0x50, 0x01, 0x84, 0x02, 0x80]; // type 40
	const SUFFIX_SEI2: &[u8] = &[0x50, 0x01, 0x05, 0x03, 0x80]; // a second type 40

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

	fn contains(haystack: &[u8], needle: &[u8]) -> bool {
		haystack.windows(needle.len()).any(|w| w == needle)
	}

	/// Decode one complete access unit handed over as a single buffer: `decode`
	/// buffers it, `flush` emits it.
	fn decode_one(split: &mut Split, buf: &mut BytesMut, pts: moq_net::Timestamp) -> Vec<crate::container::Frame> {
		let mut frames = split.decode(buf, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		frames
	}

	#[tokio::test(start_paused = true)]
	async fn reset_keeps_headers_but_discards_pictures_and_queued_frames() {
		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS])).unwrap().is_empty());
		assert!(split.decode(&annexb(&[&[0x02, 0x01]]), ts()).unwrap().is_empty());
		split.reset();
		let next = moq_net::Timestamp::from_micros(1_000).unwrap();
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].payload, annexb(&[VPS, SPS, PPS, IDR]));
		assert_eq!(frames[0].timestamp, next);

		assert!(decode_one(&mut split, &mut annexb(&[VPS, SPS, PPS, AUD]), ts()).is_empty());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].payload, annexb(&[VPS, SPS, PPS, IDR]));

		// A completed IDR and a partial delta both await a reset after decode fails.
		assert!(split.decode(&annexb(&[IDR, TRAIL, &[0x80, 0x01], AUD]), ts()).is_err());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 1, "neither the queued IDR nor the partial delta survives");
		assert_eq!(frames[0].payload, annexb(&[VPS, SPS, PPS, IDR]));
		assert!(frames[0].keyframe);
		assert_eq!(frames[0].timestamp, next);
	}

	#[tokio::test(start_paused = true)]
	async fn reset_discards_damaged_prefix_before_first_picture() {
		let mut split = Split::new();
		assert!(
			split
				.decode(&annexb(&[AUD, VPS, SPS, PPS, PREFIX_SEI, &[0x80, 0x01], AUD]), ts())
				.is_err()
		);
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[AUD, TRAIL]), ts());
		assert_eq!(frames.len(), 1);
		assert!(!frames[0].keyframe);
		assert_eq!(frames[0].payload, annexb(&[AUD, TRAIL]));
	}

	/// A picture inside the init completes with the caller's next timestamp rather than a
	/// generated one, and a later init replaces the retained sets rather than adding to them.
	#[tokio::test(start_paused = true)]
	async fn initialize_keeps_framing_and_replaces_retained_sets() {
		// PPS with pps_pic_parameter_set_id 1.
		let pps1: &[u8] = &[0x44, 0x01, 0x41, 0x72, 0xb4, 0x62, 0x40];
		let next = moq_net::Timestamp::from_micros(5_000).unwrap();

		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS, IDR])).unwrap().is_empty());
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 2);
		assert_eq!(frames[0].payload, annexb(&[VPS, SPS, PPS, IDR]));
		assert_eq!(frames[0].timestamp, next);

		// Without a reset, the open unit drops the superseded init's headers too.
		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS, pps1])).unwrap().is_empty());
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS])).unwrap().is_empty());
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(
			frames[0].payload,
			annexb(&[VPS, SPS, PPS, IDR]),
			"the superseded PPS is not sent"
		);
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(
			frames[0].payload,
			annexb(&[VPS, SPS, PPS, IDR]),
			"the superseded PPS is not retained"
		);

		let mut split = Split::new();
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS, pps1])).unwrap().is_empty());
		assert!(split.initialize(&annexb(&[VPS, SPS, PPS])).unwrap().is_empty());
		split.reset();
		let frames = decode_one(&mut split, &mut annexb(&[IDR]), next);
		assert_eq!(frames.len(), 1);
		assert_eq!(
			frames[0].payload,
			annexb(&[VPS, SPS, PPS, IDR]),
			"the superseded PPS is dropped"
		);
	}

	/// Length-prefix each NAL with a 4-byte big-endian length: the hvc1 wire shape.
	fn length_prefixed(nals: &[&[u8]]) -> Bytes {
		let mut buf = BytesMut::new();
		for nal in nals {
			buf.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			buf.extend_from_slice(nal);
		}
		buf.freeze()
	}

	/// True for the NAL types [`Hvc1`](crate::codec::h265::Hvc1) lifts out of the
	/// sample and into the hvcC.
	fn is_param_set(nal: &[u8]) -> bool {
		matches!(NalType::of(nal[0]), NalType::VPS | NalType::SPS | NalType::PPS)
	}

	/// One suffix-SEI case: name, the NALs fed to the splitter, and the access
	/// units it must emit.
	type SeiCase = (&'static str, Vec<&'static [u8]>, Vec<Vec<&'static [u8]>>);

	/// The access-unit shapes suffix SEI ownership has to get right.
	///
	/// Real x265 parameter sets, because the length-prefixed half of these cases
	/// runs the same access units through [`Hvc1`](crate::codec::h265::Hvc1),
	/// which parses the SPS to build the hvcC.
	fn suffix_sei_cases() -> Vec<SeiCase> {
		vec![
			(
				"consecutive pictures",
				vec![VPS, SPS, PPS, IDR, SUFFIX_SEI, AUD, TRAIL, SUFFIX_SEI],
				vec![vec![VPS, SPS, PPS, IDR, SUFFIX_SEI], vec![AUD, TRAIL, SUFFIX_SEI]],
			),
			(
				"multiple suffix units",
				vec![VPS, SPS, PPS, IDR, SUFFIX_SEI, SUFFIX_SEI2, AUD, TRAIL],
				vec![vec![VPS, SPS, PPS, IDR, SUFFIX_SEI, SUFFIX_SEI2], vec![AUD, TRAIL]],
			),
			(
				"suffix at EOF",
				vec![VPS, SPS, PPS, IDR, AUD, TRAIL, SUFFIX_SEI],
				vec![vec![VPS, SPS, PPS, IDR], vec![AUD, TRAIL, SUFFIX_SEI]],
			),
			(
				"prefix immediately after suffix",
				vec![VPS, SPS, PPS, IDR, SUFFIX_SEI, PREFIX_SEI, TRAIL],
				vec![vec![VPS, SPS, PPS, IDR, SUFFIX_SEI], vec![PREFIX_SEI, TRAIL]],
			),
		]
	}

	/// Annex-B: a suffix SEI opens nothing, so it stays on the picture it follows
	/// rather than moving to the next one. The EOF case is the sharp one: the
	/// stream's last NAL is a suffix SEI, and closing the access unit on it would
	/// leave `flush` with nothing to emit it in.
	#[tokio::test(start_paused = true)]
	async fn annexb_suffix_sei_stays_with_its_picture() {
		for (name, stream, expected) in suffix_sei_cases() {
			let mut split = Split::new();
			let frames = decode_one(&mut split, &mut annexb(&stream), ts());

			assert_eq!(frames.len(), expected.len(), "{name}: access unit count");
			for (i, (frame, nals)) in frames.iter().zip(&expected).enumerate() {
				assert_eq!(
					frame.payload.as_ref(),
					annexb(nals).freeze().as_ref(),
					"{name}: access unit {i}"
				);
			}
			assert!(frames[0].keyframe, "{name}: the first access unit is the keyframe");
			assert!(!frames[1].keyframe, "{name}: the second is a delta picture");
		}
	}

	/// hvc1: the same ownership survives the length-prefixed wire shape.
	/// [`Hvc1`](crate::codec::h265::Hvc1) lifts VPS/SPS/PPS into the hvcC, so each
	/// sample is the picture's own NALs, suffix SEI included and in order.
	#[tokio::test(start_paused = true)]
	async fn length_prefixed_suffix_sei_stays_with_its_picture() {
		for (name, stream, expected) in suffix_sei_cases() {
			let mut split = Split::new();
			let frames = decode_one(&mut split, &mut annexb(&stream), ts());
			let mut hvc1 = crate::codec::h265::Hvc1::new();

			assert_eq!(frames.len(), expected.len(), "{name}: access unit count");
			for (i, (frame, nals)) in frames.iter().zip(&expected).enumerate() {
				let sample = hvc1
					.transform(frame.payload.clone())
					.unwrap()
					.expect("an access unit with slice data");
				let want: Vec<&[u8]> = nals.iter().copied().filter(|nal| !is_param_set(nal)).collect();
				assert_eq!(sample.as_ref(), length_prefixed(&want).as_ref(), "{name}: sample {i}");
			}
			assert!(
				hvc1.hvcc().is_some(),
				"{name}: the keyframe's parameter sets build an hvcC"
			);
		}
	}

	/// A keyframe access unit fed as one buffer emits one self-contained frame:
	/// VPS+SPS+PPS are packaged ahead of the IDR slice and `keyframe` is set.
	#[tokio::test(start_paused = true)]
	async fn decode_packages_keyframe() {
		let mut split = Split::new();
		let frames = decode_one(&mut split, &mut annexb(&[VPS, SPS, PPS, IDR]), ts());

		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe);
		assert!(contains(&frames[0].payload, VPS));
		assert!(contains(&frames[0].payload, SPS));
		assert!(contains(&frames[0].payload, PPS));
		assert!(contains(&frames[0].payload, IDR));
	}

	/// Parameter sets fed up front (as the leading stream bytes) are cached and
	/// re-inserted ahead of a later bare IDR, so the keyframe is self-contained
	/// even when the stream never repeats its parameter sets inline.
	#[tokio::test(start_paused = true)]
	async fn params_then_bare_keyframe_self_contained() {
		let mut split = Split::new();
		// The leading VPS/SPS/PPS carry no slice, so they complete no frame yet.
		assert!(split.decode(&annexb(&[VPS, SPS, PPS]), ts()).unwrap().is_empty());

		let frames = decode_one(&mut split, &mut annexb(&[IDR]), ts());
		assert_eq!(frames.len(), 1);
		assert!(frames[0].keyframe);
		assert!(contains(&frames[0].payload, VPS));
		assert!(contains(&frames[0].payload, SPS));
		assert!(contains(&frames[0].payload, PPS));
	}

	/// A source that defines two PPS (and is otherwise normal) once, then sends a
	/// bare IDR: both cached PPS must be re-injected on the keyframe, not just the
	/// last one. Regression for the multi-PPS collapse.
	#[tokio::test(start_paused = true)]
	async fn reinjects_all_cached_pps_on_keyframe() {
		const PPS1: &[u8] = &[0x44, 0x01, 0x41]; // a second PPS, id 1

		let mut split = Split::new();
		let first = decode_one(&mut split, &mut annexb(&[VPS, SPS, PPS, PPS1, IDR]), ts());
		assert_eq!(first.len(), 1);
		assert!(first[0].keyframe);

		// Bare IDR: the splitter re-injects VPS + SPS + both PPS in order.
		let second = decode_one(&mut split, &mut annexb(&[IDR]), ts());
		assert_eq!(second.len(), 1);
		assert!(second[0].keyframe);
		assert_eq!(
			second[0].payload.as_ref(),
			annexb(&[VPS, SPS, PPS, PPS1, IDR]).freeze().as_ref()
		);
	}

	/// A bare IDR arriving right after a delta picture in the same decode chunk must
	/// open its own access unit, not fold into the delta's frame. Without closing the
	/// open slice on the IDR's first slice, the two AUs merge and the result is
	/// mis-flagged as a keyframe.
	#[tokio::test(start_paused = true)]
	async fn bare_idr_after_delta_splits() {
		let mut split = Split::new();
		// One chunk: keyframe, a delta picture, then a bare IDR (no inline params).
		let frames = split
			.decode(&annexb(&[VPS, SPS, PPS, IDR, TRAIL, IDR, AUD]), ts())
			.unwrap();

		assert_eq!(frames.len(), 2);
		assert!(frames[0].keyframe, "first AU is the keyframe");
		assert!(!frames[1].keyframe, "the delta picture must not be flagged a keyframe");
		assert_eq!(frames[1].payload.as_ref(), annexb(&[TRAIL]).freeze().as_ref());

		// Flushing closes the bare IDR as its own self-contained keyframe.
		let tail = split.flush(ts()).unwrap();
		assert_eq!(tail.len(), 1);
		assert!(tail[0].keyframe);
		assert_eq!(
			tail[0].payload.as_ref(),
			annexb(&[VPS, SPS, PPS, IDR]).freeze().as_ref()
		);
	}

	/// A keyframe that presents a smaller parameter set than a prior one reinits
	/// the retained set: the dropped PPS must not be re-injected on later bare
	/// keyframes.
	#[tokio::test(start_paused = true)]
	async fn reinit_drops_superseded_pps_on_keyframe() {
		const PPS1: &[u8] = &[0x44, 0x01, 0x41]; // id 1

		let mut split = Split::new();
		let _ = decode_one(&mut split, &mut annexb(&[VPS, SPS, PPS, PPS1, IDR]), ts());
		let _ = decode_one(&mut split, &mut annexb(&[VPS, SPS, PPS, IDR]), ts());
		let third = decode_one(&mut split, &mut annexb(&[IDR]), ts());

		assert_eq!(third.len(), 1);
		assert!(third[0].keyframe);
		assert_eq!(
			third[0].payload.as_ref(),
			annexb(&[VPS, SPS, PPS, IDR]).freeze().as_ref()
		);
	}

	/// An enhancement layer's parameter sets are retained beside the base layer's and re-injected
	/// on a bare keyframe, even one reusing the base SPS's id or using the multi-layer layout. A
	/// keyframe redefining only the enhancement layer's keeps the base layer's, re-injected ahead
	/// in dependency order.
	#[tokio::test(start_paused = true)]
	async fn retains_enhancement_layer_parameter_sets() {
		use crate::codec::h265::fixtures::{MV_PPS_LAYER1, MV_SPS_LAYER1};

		// The base SPS moved to layer 1: the base layout, and the base SPS's id 0.
		let mut same_id = SPS.to_vec();
		same_id[1] = 0x09;
		for layer1 in [MV_SPS_LAYER1, &same_id] {
			let mut split = Split::new();
			let au = [VPS, SPS, layer1, PPS, MV_PPS_LAYER1, IDR];
			let first = decode_one(&mut split, &mut annexb(&au), ts());
			assert_eq!(first[0].payload.as_ref(), annexb(&au).freeze().as_ref());

			let bare = decode_one(&mut split, &mut annexb(&[IDR]), ts());
			assert!(bare[0].keyframe);
			assert_eq!(bare[0].payload.as_ref(), annexb(&au).freeze().as_ref());

			let partial = decode_one(
				&mut split,
				&mut annexb(&[AUD, layer1, MV_PPS_LAYER1, PREFIX_SEI, IDR]),
				ts(),
			);
			let full = [AUD, VPS, SPS, layer1, PPS, MV_PPS_LAYER1, PREFIX_SEI, IDR];
			assert_eq!(partial[0].payload.as_ref(), annexb(&full).freeze().as_ref());
			let bare = decode_one(&mut split, &mut annexb(&[IDR]), ts());
			assert_eq!(bare[0].payload.as_ref(), annexb(&au).freeze().as_ref());
		}
	}

	/// A layered access unit (MV-HEVC) carries the enhancement picture after the base picture, its
	/// first slice flagged first_slice_segment_in_pic_flag too, in the order x265 4.2 writes it
	/// (`--num-views 2`). Only the base picture opens an access unit, so each stays one frame:
	/// a keyframe for the IRAP pair, then a delta frame for the trailing pair.
	#[tokio::test(start_paused = true)]
	async fn enhancement_picture_stays_in_its_access_unit() {
		use crate::codec::h265::fixtures::{MV_PPS_LAYER1, MV_SPS_LAYER1};

		const IDR_LAYER1: &[u8] = &[0x26, 0x09, 0x80, 0xbb];
		const TRAIL_LAYER1: &[u8] = &[0x02, 0x09, 0x80, 0x44];
		// The enhancement layer's prefix SEI and parameter sets may precede its picture too.
		const PREFIX_SEI_LAYER1: &[u8] = &[0x4e, 0x09, 0x01, 0x04, 0x80];

		let key = [VPS, SPS, MV_SPS_LAYER1, PPS, MV_PPS_LAYER1, PREFIX_SEI, IDR, IDR_LAYER1];
		let delta = [TRAIL, PREFIX_SEI_LAYER1, MV_PPS_LAYER1, TRAIL_LAYER1];
		let mut buf = annexb(&key);
		buf.extend_from_slice(&annexb(&delta));

		let mut split = Split::new();
		let mut frames = split.decode(&buf, ts()).unwrap();
		frames.extend(split.flush(ts()).unwrap());

		assert_eq!(frames.len(), 2);
		assert!(frames[0].keyframe);
		assert_eq!(frames[0].payload.as_ref(), annexb(&key).freeze().as_ref());
		assert!(!frames[1].keyframe);
		assert_eq!(frames[1].payload.as_ref(), annexb(&delta).freeze().as_ref());
	}

	/// A layered keyframe may carry the enhancement layer's parameter sets between the base and
	/// enhancement slices; they are retained like those before the base slice, so a later bare
	/// keyframe re-injects them.
	#[tokio::test(start_paused = true)]
	async fn retains_enhancement_sets_after_the_base_slice() {
		use crate::codec::h265::fixtures::{MV_PPS_LAYER1, MV_SPS_LAYER1};

		const IDR_LAYER1: &[u8] = &[0x26, 0x09, 0x80, 0xbb];

		let mut split = Split::new();
		let key = [VPS, SPS, PPS, IDR, MV_SPS_LAYER1, MV_PPS_LAYER1, IDR_LAYER1];
		let first = decode_one(&mut split, &mut annexb(&key), ts());
		assert_eq!(first[0].payload.as_ref(), annexb(&key).freeze().as_ref());

		let bare = decode_one(&mut split, &mut annexb(&[IDR, IDR_LAYER1]), ts());
		assert!(bare[0].keyframe);
		let full = [VPS, SPS, MV_SPS_LAYER1, PPS, MV_PPS_LAYER1, IDR, IDR_LAYER1];
		assert_eq!(bare[0].payload.as_ref(), annexb(&full).freeze().as_ref());
	}
}

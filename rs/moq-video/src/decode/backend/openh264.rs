//! Software H.264 decode backend via Cisco's openh264 (vendored, statically linked).
//!
//! The portable fallback when no hardware decoder is available. Accepts Annex-B
//! H.264 access units (SPS/PPS inline ahead of each keyframe) and returns packed
//! I420.
//!
//! openh264 starts only at an IDR picture. It loses every picture of an open GOP, whose keyframe
//! is a non-IDR I picture, so `moq-transcode` aborts those groups. The `kodecs-h264`
//! backend decodes them, but must be named in a build with `openh264`, which is preferred over it.

mod output_order;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

use bytes::Bytes;
use moq_net::Timestamp;
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use openh264_sys2::{
	DECODING_STATE, dsBitstreamError, dsDataErrorConcealed, dsDepLayerLost, dsErrorFree, dsNoParamSets, dsOutOfMemory,
	dsRefListNullPtrs, dsRefLost,
};

use super::{Backend, Codec, Config, Stream};
use crate::frame::{I420, Surface};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "openh264";

/// The decoding states that describe one picture rather than the decoder.
///
/// Every one of them is ordinary in a live stream. A skipped group loses the
/// reference chain (`dsRefLost`), a subscriber that joins mid-sequence has no
/// parameter sets yet (`dsNoParamSets`), a truncated access unit is a bitstream
/// error, and openh264 reports `dsOutOfMemory` when its picture pool runs dry,
/// having already reinitialised itself before returning. In all of them the
/// decoder is still usable and the next keyframe restores the picture, so they
/// cost a picture rather than the stream.
///
/// `dsInvalidArgument` and `dsInitialOptExpected` are absent on purpose: they
/// say the decoder was driven wrongly, which no amount of further bitstream
/// fixes. So is `dsDstBufNeedExpan`, which says the picture does not fit the
/// buffer handed in. `dsFramePending` is absent because it is not a lost
/// picture at all: `codec_app_def.h` defines it as needing more throughput
/// before a picture comes out, and openh264 only ever sets it while parsing
/// without decoding, which this backend never asks for.
const PICTURE_LOST: DECODING_STATE = dsRefLost
	| dsBitstreamError
	| dsDepLayerLost
	| dsNoParamSets
	| dsDataErrorConcealed
	| dsRefListNullPtrs
	| dsOutOfMemory;

/// The subset of [`PICTURE_LOST`] after which openh264 has emptied its
/// reordering buffer.
///
/// This is the distinction the timestamp queue turns on. `DecodeFrame2WithCtx`
/// calls `ResetDecoder` for exactly these two before returning
/// (`welsDecoderExt.cpp`), and `ResetDecoder` runs
/// `ResetReorderingPictureBuffers`, so every picture the decoder was holding is
/// gone and the timestamps waiting for those pictures are stale.
///
/// The rest fall through to `ReorderPicturesInDisplay` with the buffer intact.
/// Their pictures are still coming, so discarding the queue there would hand
/// each of them the timestamp of a picture several places later: on a stream
/// that reorders, one skipped group would leave the whole rest of the session
/// stamped a reordering depth early, spacing intact, and nothing would look
/// wrong except that the audio never lines up again.
const DECODER_RESET: DECODING_STATE = dsOutOfMemory | dsRefListNullPtrs;

/// How many access unit timestamps may be outstanding before the oldest is
/// dropped.
///
/// H.264 caps the decoded picture buffer at 16 frames, so a conforming stream
/// never has more than that many pictures in flight and this is only reached by
/// one that codes pictures the decoder never hands back. The cap keeps that from
/// growing without bound.
const MAX_PENDING: usize = 32;

/// An outstanding access unit's timestamp, ordered by time.
///
/// [`Timestamp`] has no [`Ord`], since an unscaled one orders against no scaled
/// one. `decode` refuses an unscaled timestamp, and scaled ones order totally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending(Timestamp);

impl Ord for Pending {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.0.partial_cmp(&other.0).unwrap_or(std::cmp::Ordering::Equal)
	}
}

impl PartialOrd for Pending {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

pub(crate) struct Openh264 {
	decoder: Decoder,
	/// The timestamps of access units whose picture has not come out yet.
	///
	/// Access units arrive in decode order and pictures come back in display
	/// order, which differ as soon as the stream codes B slices, so the
	/// timestamp handed to the call a picture falls out of is not that picture's.
	/// A conforming decoder never releases a picture before every picture that
	/// displays ahead of it has been fed in, so the oldest timestamp still
	/// outstanding always belongs to the next picture out.
	pending: BinaryHeap<Reverse<Pending>>,
	/// Access units the decoder has refused since the last picture came out, so
	/// a run of them logs once rather than once per picture.
	missing: u64,
	/// Every picture lost since open, which no recovery or flush resets.
	lost: u64,
	/// Whether openh264 holds the current sequence's pictures in its reordering
	/// buffer, rather than outputting each as it decodes.
	reordering: bool,
	/// The parameter sets seen, to tell which SPS each picture uses.
	sequences: output_order::Sequences,
	ready: VecDeque<Frame>,
}

/// Builds an openh264 decoder configured the way this backend needs one.
///
/// Shared with [`Backend::flush`], which replaces the decoder rather than
/// reusing it: draining goes through `FlushFrame`, whose picture release is the
/// one that does not work single threaded, so every picture drained leaks a
/// slot from a pool of `num_ref_frames + 2`. At the end of a track that costs
/// nothing, because the decoder is about to be dropped. `Decoder::flush` is
/// public and documented as leaving the decoder usable, though, so a caller
/// draining at every seek would exhaust the pool in two or three of them and
/// then lose a group to the reset that follows.
fn new_decoder() -> Result<Decoder, Error> {
	let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
	Decoder::with_api_config(OpenH264API::from_source(), config)
		.map_err(|e| Error::codec(anyhow::anyhow!("openh264 decoder init: {e}")))
}

impl Openh264 {
	pub(super) fn configuration(stream: &Stream) -> Result<(), Error> {
		if stream.interlaced {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} cannot decode interlaced video"
			)));
		}
		Ok(())
	}

	/// openh264 decodes H.264 only; `config` is accepted for signature parity
	/// (no hardware scaler; callers scale the CPU frames themselves).
	pub(crate) fn open(stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::configuration(stream)?;
		let codec = stream.codec;
		Ok(Box::new(Self::new(codec, config)?))
	}

	/// The decoder itself, for a caller that wants the concrete type: the tests
	/// drain it through a method the [`Backend`] trait does not carry.
	fn new(codec: Codec, _config: &Config) -> Result<Self, Error> {
		if codec != Codec::H264 {
			return Err(Error::codec(anyhow::anyhow!(
				"openh264 cannot decode {}",
				codec.label()
			)));
		}
		// `Flush::NoFlush`, against the crate's default. The default calls
		// `FlushFrame` after any decode that produced no picture, and
		// `FlushFrame` releases the reordering slot through a picture buffer
		// pointer openh264 only sets on its threaded path: single threaded that
		// pointer is null, so the picture is handed out and its reference count
		// never comes back down. The pool holds `num_ref_frames + 2` pictures, so
		// a stream that reorders (any stream with B slices) exhausts it within a
		// second, and every access unit after that fails with `dsOutOfMemory`
		// until the next keyframe. Letting openh264 release pictures on its own
		// schedule costs one picture of delay at the start of a reordering
		// sequence and nothing at all on a baseline one.
		let decoder = new_decoder()?;

		tracing::info!(decoder = NAME, "opened H.264 decoder");
		Ok(Self {
			decoder,
			pending: BinaryHeap::new(),
			missing: 0,
			lost: 0,
			reordering: false,
			sequences: output_order::Sequences::default(),
			ready: VecDeque::new(),
		})
	}

	/// Records an access unit the decoder refused.
	///
	/// Succeeds with no picture for a state that describes the picture, so
	/// playback carries on and recovers at the next keyframe, and returns the
	/// error itself for a state that describes the decoder.
	///
	/// Only a state in [`DECODER_RESET`] takes the outstanding timestamps with
	/// it. After the others the decoder still holds the pictures those
	/// timestamps belong to.
	fn picture_lost(&mut self, timestamp: Timestamp, err: &openh264::Error) -> Result<(), Error> {
		let state = i32::try_from(err.native_code()).unwrap_or(dsErrorFree);
		if state == dsErrorFree || state & !PICTURE_LOST != 0 {
			return Err(Error::codec(anyhow::anyhow!("openh264 decode: {err}")));
		}

		// Whatever the reset drops goes with this access unit, which is pending too
		// unless it held no slice.
		let mut dropped = 1;
		if state & DECODER_RESET != 0 {
			dropped = dropped.max(self.pending.len());
			self.pending.clear();
		} else {
			// The decoder kept every older reordered picture, but refused this
			// access unit. Remove its timestamp by value: it need not be the oldest
			// timestamp in the heap when access units arrive in decode order.
			let mut removed = false;
			self.pending.retain(|pending| {
				if !removed && pending.0.0 == timestamp {
					removed = true;
					false
				} else {
					true
				}
			});
		}
		self.missing += 1;
		self.lost += dropped as u64;
		if self.missing == 1 {
			tracing::warn!(
				decoder = NAME,
				state = format_args!("{state:#06x}"),
				"picture lost, waiting for the next keyframe"
			);
		} else {
			tracing::trace!(decoder = NAME, state = format_args!("{state:#06x}"), "picture lost");
		}
		Ok(())
	}

	/// Takes the timestamp the next picture out belongs to, reporting a recovery
	/// on the way if pictures had been going missing.
	fn picture_out(&mut self) -> Option<Timestamp> {
		if self.missing > 0 {
			tracing::info!(decoder = NAME, lost = self.missing, "picture recovered");
			self.missing = 0;
		}
		self.pending.pop().map(|Reverse(Pending(timestamp))| timestamp)
	}

	/// Remembers `timestamp` as belonging to a picture still to come.
	fn picture_in(&mut self, timestamp: Timestamp) {
		self.pending.push(Reverse(Pending(timestamp)));
		if self.pending.len() > MAX_PENDING {
			// Preserve the oldest timestamps, which are the pictures the decoder
			// could still hand out next, and discard the newest. Only a stream that
			// never hands its pictures back gets here, so rebuilding the small heap
			// does not matter.
			let mut kept: Vec<_> = self.pending.drain().collect();
			kept.sort_unstable_by_key(|pending| pending.0);
			kept.truncate(MAX_PENDING);
			self.pending = kept.into_iter().collect();
		}
	}

	/// Queue the pictures the decoder still holds, each stamped with its access
	/// unit's timestamp.
	fn drain_tail(&mut self) -> Result<(), Error> {
		let tail = self
			.decoder
			.flush_remaining()
			.map_err(|e| Error::codec(anyhow::anyhow!("openh264 flush: {e}")))?;
		// `tail` borrows the decoder, so copy the pictures before taking their
		// timestamps. The placeholder is replaced before any frame reaches a
		// caller; an unstamped picture is dropped below.
		let start = self.ready.len();
		for yuv in tail.iter() {
			match picture(yuv, Timestamp::ZERO) {
				Ok(frame) => self.ready.push_back(frame),
				Err(err) => {
					self.ready.truncate(start);
					return Err(err);
				}
			}
		}
		drop(tail);

		// Once the timestamps run out they stay out, so the unstamped pictures are
		// the trailing ones.
		let mut stamped = start;
		while stamped < self.ready.len()
			&& let Some(timestamp) = self.picture_out()
		{
			self.ready[stamped].timestamp = timestamp;
			stamped += 1;
		}
		let unstamped = self.ready.len() - stamped;
		if unstamped > 0 {
			self.ready.truncate(stamped);
			self.lost += unstamped as u64;
			tracing::warn!(
				decoder = NAME,
				dropped = unstamped,
				"flushed pictures had no timestamp waiting for them"
			);
		}
		Ok(())
	}
}

/// Copies one decoded picture out of openh264's own buffers.
fn picture(yuv: &impl YUVSource, timestamp: Timestamp) -> Result<Frame, Error> {
	let (width, height) = yuv.dimensions();
	if width % 2 != 0 || height % 2 != 0 {
		return Err(Error::codec(anyhow::anyhow!(
			"decoded frame has odd dimensions {width}x{height}, expected 4:2:0"
		)));
	}
	let (y_stride, uv_stride, _) = yuv.strides();

	let frame = I420::from_planes(
		yuv.y(),
		yuv.u(),
		yuv.v(),
		y_stride,
		uv_stride,
		crate::Size::new(width as u32, height as u32),
	)?;
	Ok(Frame::new(timestamp, Surface::I420(frame)))
}

impl Backend for Openh264 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// Video is timed: pictures are reordered by time, which an unscaled one lacks.
		if timestamp.scale().is_none() {
			return Err(moq_net::TimeOverflow.into());
		}

		// openh264 holds a picture of a Main or High stream until the next one
		// even when the SPS rules reordering out; relabelled, it does not.
		let relabelled = self.sequences.relabel(&access_unit);
		if let Some(immediate) = relabelled.immediate {
			// A sequence openh264 outputs immediately skips its reordering buffer,
			// abandoning the pictures held there while their timestamps stay
			// queued, which would stamp every later picture early. So drain them
			// first, as at the end of a stream.
			if immediate && self.reordering {
				self.flush()?;
			}
			self.reordering = !immediate;
		}
		let access_unit = relabelled.access_unit.unwrap_or(access_unit);
		// A keyframe owes a picture even when damage left it no slice.
		if relabelled.coded || keyframe {
			self.picture_in(timestamp);
		}
		// `None` means the decoder took the access unit but has no picture yet:
		// parameter sets only, or a picture its reordering buffer is holding.
		// The timestamp is corrected below, once the borrow of the decoder ends.
		let decoded = match self.decoder.decode(&access_unit) {
			Ok(Some(yuv)) => Some(picture(&yuv, timestamp)?),
			Ok(None) => None,
			Err(err) => return self.picture_lost(timestamp, &err),
		};

		if let Some(mut frame) = decoded {
			if let Some(timestamp) = self.picture_out() {
				frame.timestamp = timestamp;
			}
			self.ready.push_back(frame);
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}

	/// Queue the reordered pictures still buffered at the end of the stream.
	fn flush(&mut self) -> Result<(), Error> {
		let tail = self.drain_tail();
		// Slices it took without an error and never turned into a picture, such as a
		// truncated one.
		self.lost += self.pending.len() as u64;
		self.pending.clear();
		self.missing = 0;
		self.reordering = false;
		// Replaced whatever the drain did, so a failed one does not carry its
		// state into the next stream. `FlushFrame` also leaks a single-threaded
		// decoder's picture-pool slots, so a drained decoder is never reused.
		self.decoder = new_decoder().map_err(|err| Error::CodecGone(format!("openh264 decoder replacement: {err}")))?;
		tail
	}

	fn lost(&self) -> u64 {
		self.lost
	}

	fn name(&self) -> &str {
		NAME
	}
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use moq_mux::codec::annexb;

	use super::*;

	/// libx264 at High profile with three B frames, 30 pictures at 64x64 and a
	/// keyframe every 15. Generated with:
	///
	/// ```text
	/// ffmpeg -f lavfi -i "testsrc2=s=64x64:r=30" -frames:v 30 -c:v libx264 \
	///     -profile:v high -bf 3 -g 15 -pix_fmt yuv420p -f h264 \
	///     bframes_64x64_pattern_30f.h264
	/// ```
	const BFRAMES: &[u8] = include_bytes!("../test_data/bframes_64x64_pattern_30f.h264");

	/// How many pictures the fixture codes.
	const PICTURES: usize = 30;

	/// The interval between fixture pictures: 30fps, the rate it was generated at.
	const FRAME_MICROS: u64 = 33_333;

	fn nal_type(nal: &Bytes) -> u8 {
		nal.first().map_or(0, |b| b & 0x1f)
	}

	/// Splits an Annex-B stream into one access unit per coded picture.
	///
	/// A slice opens a new access unit, and so does a parameter set, SEI, or
	/// delimiter that follows one: libx264 writes the parameter sets immediately
	/// ahead of each IDR, so they belong to the picture after them.
	fn access_units() -> Vec<(Bytes, bool)> {
		let mut buf = Bytes::from_static(BFRAMES);
		let mut iter = annexb::NalIterator::new(&mut buf);
		let mut nals: Vec<Bytes> = iter
			.by_ref()
			.map(|nal| nal.expect("fixture is valid Annex-B"))
			.collect();
		nals.extend(iter.flush().expect("fixture is valid Annex-B"));

		let is_slice = |nal: &Bytes| matches!(nal_type(nal), 1 | 5);
		let mut units = Vec::new();
		let mut current: Vec<Bytes> = Vec::new();
		for nal in nals {
			if current.iter().any(is_slice) && matches!(nal_type(&nal), 1 | 5 | 6 | 7 | 8 | 9) {
				units.push((
					annexb::build_prefix(current.iter()),
					current.iter().any(|nal| nal_type(nal) == 5),
				));
				current.clear();
			}
			current.push(nal);
		}
		if current.iter().any(is_slice) {
			units.push((
				annexb::build_prefix(current.iter()),
				current.iter().any(|nal| nal_type(nal) == 5),
			));
		}
		assert_eq!(units.len(), PICTURES, "the fixture split wrongly");
		units
	}

	fn at(index: usize) -> Timestamp {
		Timestamp::from_micros(index as u64 * FRAME_MICROS).expect("fixture timestamp")
	}

	fn open() -> Openh264 {
		Openh264::new(Codec::H264, &Config::new()).expect("the software decoder always opens")
	}

	fn decode_fixture(broken: Option<usize>) -> Vec<Frame> {
		let mut decoder = open();
		let mut frames = Vec::new();
		for (index, (payload, keyframe)) in access_units().into_iter().enumerate() {
			let payload = if broken == Some(index) {
				payload.slice(..payload.len() / 3)
			} else {
				payload
			};
			frames.extend(
				decoder
					.decode_all(payload, at(index), keyframe)
					.unwrap_or_else(|e| panic!("access unit {index} ended the stream: {e}")),
			);
		}
		frames.extend(decoder.flush_all().expect("the drain works"));
		frames
	}

	fn pixels(frame: &Frame) -> Vec<u8> {
		frame.surface.to_i420().expect("software output is I420").data.clone()
	}

	/// Draining goes through the release path that does not work single
	/// threaded, so the decoder is replaced rather than reused. Flushing
	/// repeatedly on a reordering stream would otherwise exhaust the pool.
	#[test]
	fn repeated_flushes_keep_decoding() {
		let mut decoder = open();
		for round in 0..6 {
			let mut decoded = 0;
			for (index, (payload, keyframe)) in access_units().into_iter().enumerate() {
				decoded += decoder
					.decode_all(payload, at(index), keyframe)
					.unwrap_or_else(|e| panic!("round {round} access unit {index}: {e}"))
					.len();
			}
			decoded += decoder.flush_all().expect("the drain works").len();
			assert_eq!(decoded, PICTURES, "round {round} lost pictures");
		}
	}

	/// A reordered picture carries the timestamp of the access unit it was coded
	/// in, not of the call it fell out of. The two differ by several frames once
	/// B slices are in play, so stamping a picture with the call's timestamp
	/// scrambles playout.
	#[test]
	fn reordered_pictures_keep_their_own_timestamps() {
		let mut decoder = open();
		let mut timestamps = Vec::new();
		for (index, (payload, keyframe)) in access_units().into_iter().enumerate() {
			for frame in decoder.decode_all(payload, at(index), keyframe).expect("decodes") {
				timestamps.push(frame.timestamp.as_micros().unwrap());
			}
		}
		for frame in decoder.flush_all().expect("the drain works") {
			timestamps.push(frame.timestamp.as_micros().unwrap());
		}

		let expected: Vec<u128> = (0..PICTURES).map(|i| at(i).as_micros().unwrap()).collect();
		assert_eq!(timestamps, expected, "pictures came out mis-stamped");
	}

	/// A truncated access unit costs the picture, not the stream: the decoder
	/// keeps taking access units and the next keyframe restores the picture.
	#[test]
	fn a_truncated_access_unit_costs_pictures_not_the_stream() {
		let mut decoder = open();
		let units = access_units();
		let broken = 5;
		let mut decoded = 0;
		let mut recovered = 0;
		for (index, (payload, keyframe)) in units.into_iter().enumerate() {
			let payload = if index == broken {
				payload.slice(..payload.len() / 3)
			} else {
				payload
			};
			let frames = decoder
				.decode_all(payload, at(index), keyframe)
				.unwrap_or_else(|e| panic!("access unit {index} ended the stream: {e}"))
				.len();
			decoded += frames;
			// The fixture's second keyframe is at 15, so anything after it is the
			// decoder having carried on rather than pictures buffered before the
			// break.
			if index > broken {
				recovered += frames;
			}
		}
		assert!(decoded > 0, "nothing decoded at all");
		assert!(recovered > 0, "the decoder never recovered from the truncated unit");
	}

	/// A refused access unit is removed from the pending timestamps by value. In
	/// decode order it may be newer than reordered pictures still in the decoder,
	/// so popping the oldest would shift every later picture's presentation time.
	#[test]
	fn a_truncated_access_unit_does_not_shift_later_timestamps() {
		let clean = decode_fixture(None);
		let expected: HashMap<Vec<u8>, Timestamp> =
			clean.iter().map(|frame| (pixels(frame), frame.timestamp)).collect();
		assert_eq!(expected.len(), clean.len(), "fixture pictures are not unique");

		let broken = 5;
		let mut recovered = 0;
		for frame in decode_fixture(Some(broken)) {
			let Some(timestamp) = expected.get(&pixels(&frame)) else {
				continue;
			};
			assert_eq!(
				frame.timestamp, *timestamp,
				"a surviving picture was stamped as a lost one"
			);
			if *timestamp >= at(15) {
				recovered += 1;
			}
		}
		assert!(recovered > 0, "the second GOP never recovered clean pictures");
	}

	/// A Main stream whose SPS rules reordering out comes out picture by
	/// picture, as a Baseline one does, though openh264 itself would hold each
	/// picture until the next: libx264's with picture order count type 2, and
	/// kodecs-vaapi's with type 0 and a VUI that bounds reordering at 0 frames.
	/// The pictures are the ones openh264 decodes from the stream as it is.
	#[test]
	fn a_main_stream_without_reordering_is_not_held_back() {
		for (name, stream) in [
			("libx264", &include_bytes!("../test_data/main_64x64_yellow_5f.h264")[..]),
			(
				"kodecs-vaapi",
				&include_bytes!("../test_data/main_poc0_64x64_pattern_5f.h264")[..],
			),
		] {
			let units = crate::decode::conformance::split(stream);
			assert_eq!(units.len(), 5, "{name}: the fixture split wrongly");

			let mut unchanged = new_decoder().expect("the software decoder always opens");
			let mut expected = Vec::new();
			for unit in &units {
				if let Some(yuv) = unchanged.decode(&unit.payload).expect("decode") {
					expected.push(pixels(&picture(&yuv, unit.timestamp).unwrap()));
				}
			}
			for yuv in unchanged.flush_remaining().expect("flush") {
				expected.push(pixels(&picture(&yuv, Timestamp::ZERO).unwrap()));
			}
			assert_eq!(expected.len(), units.len(), "{name}: openh264 lost a picture");

			let mut decoder = open();
			for (index, unit) in units.into_iter().enumerate() {
				let decoded = decoder
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode");
				let timestamps: Vec<_> = decoded.iter().map(|frame| frame.timestamp).collect();
				assert_eq!(
					timestamps,
					[unit.timestamp],
					"{name}: access unit {index} was held back"
				);
				assert!(
					pixels(&decoded[0]) == expected[index],
					"{name}: picture {index} differs"
				);
			}
			assert!(decoder.flush_all().expect("flush").is_empty(), "{name}");
		}
	}

	/// A sequence openh264 outputs immediately, following one it reorders with
	/// no flush between, first hands out the reordered sequence's held pictures,
	/// each with its own timestamp, then its own pictures on time.
	#[test]
	fn switching_to_immediate_output_keeps_held_pictures() {
		let mut decoder = open();
		let mut timestamps = Vec::new();
		for (index, (payload, keyframe)) in access_units().into_iter().enumerate() {
			for frame in decoder.decode_all(payload, at(index), keyframe).expect("decodes") {
				timestamps.push(frame.timestamp);
			}
		}
		let vaapi = crate::decode::conformance::split(include_bytes!("../test_data/main_poc0_64x64_pattern_5f.h264"));
		for (index, unit) in vaapi.into_iter().enumerate() {
			let timestamp = at(PICTURES + index);
			let decoded = decoder
				.decode_all(unit.payload, timestamp, unit.keyframe)
				.expect("decodes");
			assert_eq!(
				decoded.last().map(|frame| frame.timestamp),
				Some(timestamp),
				"access unit {index} of the immediate sequence was held back"
			);
			timestamps.extend(decoded.iter().map(|frame| frame.timestamp));
		}
		assert!(decoder.flush_all().expect("flush").is_empty());

		let expected: Vec<_> = (0..PICTURES + 5).map(at).collect();
		assert_eq!(timestamps, expected, "pictures were lost or mis-stamped");
	}

	/// A relabelled stream keeps decoding through a change of SPS and of picture
	/// size, back and forth. A relabelled SPS turns on openh264's SVC checks for
	/// the rest of the decoder's life, the picture width among them, so this
	/// changes size after one, and goes through a Baseline sequence that is not
	/// relabelled itself on the way.
	#[test]
	fn a_relabelled_stream_changes_size() {
		let sequences: [&'static [u8]; 4] = [
			include_bytes!("../test_data/main_64x64_yellow_5f.h264"),
			include_bytes!("../test_data/seq_100x66_pattern_5f.h264"),
			include_bytes!("../test_data/main_poc0_64x64_pattern_5f.h264"),
			include_bytes!("../test_data/seq_100x66_pattern_5f.h264"),
		];
		let mut decoder = open();
		let mut at = 0;
		for stream in sequences {
			let mut alone = open();
			for unit in crate::decode::conformance::split(stream) {
				let expected = alone
					.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe)
					.expect("decode");
				let timestamp = Timestamp::from_micros(at * FRAME_MICROS).expect("timestamp");
				at += 1;
				let decoded = decoder
					.decode_all(unit.payload, timestamp, unit.keyframe)
					.expect("decode");
				assert_eq!(
					decoded.len(),
					1,
					"access unit {at} came out as {} pictures",
					decoded.len()
				);
				assert!(pixels(&decoded[0]) == pixels(&expected[0]), "picture {at} differs");
			}
		}
		assert!(decoder.flush_all().expect("flush").is_empty());
	}

	/// A malformed stream can code pictures OpenH264 never returns. The bound on
	/// pending timestamps keeps the oldest candidates and drops the newest one.
	#[test]
	fn pending_limit_preserves_the_next_picture() {
		let mut decoder = open();
		for index in 0..=MAX_PENDING {
			decoder.picture_in(at(index));
		}

		let timestamps: Vec<_> = std::iter::from_fn(|| decoder.picture_out()).collect();
		let expected: Vec<_> = (0..MAX_PENDING).map(at).collect();
		assert_eq!(timestamps, expected);
	}
}

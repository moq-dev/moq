//! Hardware H.264 / H.265 backend via Android MediaCodec (`AMediaCodec`).
//!
//! Runs the codec in synchronous ByteBuffer mode: each raw frame is written into
//! a dequeued input buffer as NV12, and the finished access units are drained
//! back out. MediaCodec emits Annex-B, which is what the matching catalog
//! importer wants (`moq_mux` avc3 / hev1 mode), so unlike VideoToolbox there is
//! no AVCC rewrite. The parameter sets arrive once as a codec-config buffer and
//! are prepended to every keyframe that doesn't already carry them, which is
//! what makes each IDR independently decodable.
//!
//! The codec is a queued device: it encodes frame N while frame N+k goes in, so
//! an access unit is stamped with the frame it belongs to, found through the
//! sample time the codec echoes back in its `BufferInfo`, rather than with
//! whatever frame happens to be going in at the time.
//!
//! Two things the NDK only exposes from API 28, above the API 26 this crate
//! builds against:
//!
//! - The input buffer geometry (`AMediaCodec_getInputFormat`), so the NV12 is
//!   written tightly packed at the configured resolution. A device whose encoder
//!   pads its input rows is the gap.
//! - The name of the codec that was opened (`AMediaCodec_getName`), so a device
//!   with no hardware encoder for the requested codec gets the AOSP software one
//!   under this name instead of falling through to openh264. MediaCodec hands
//!   back the device's preferred encoder, which is the hardware one wherever
//!   there is one. The visible consequence is that
//!   [`Backend::Hardware`](crate::encode::Backend::Hardware) cannot be enforced here:
//!   this backend sits in the hardware table and answers even where the device
//!   has only a software encoder.
//!
//! The codec is created, driven, and dropped on the dedicated encode thread (see
//! `encode::sink`), which is what lets the blocking waits here not park a tokio
//! worker.

use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::time::Duration;

use bytes::Bytes;
use moq_net::Timestamp;
use ndk::media::media_codec::{
	self, BufferInfo, DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodecDirection, OutputBuffer,
};
use ndk::media::media_format::MediaFormat;
use ndk::media_error::MediaError;

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Qp};
use super::{Backend, Encoded};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::mediacodec::{Drained, Keyframe, STUCK, Stall, take_timestamp, with_parameter_sets};
use crate::{Error, Frame, I420};

pub(crate) const NAME: &str = "mediacodec";

/// The MIME types MediaCodec names the two codecs by.
const MIME_H264: &str = "video/avc";
const MIME_H265: &str = "video/hevc";

// `AMediaFormat` keys. The NDK ships them as `AMEDIAFORMAT_KEY_*` string
// constants that the `ndk` crate does not re-export; they are the same strings
// `android.media.MediaFormat` documents.
const KEY_MIME: &str = "mime";
const KEY_WIDTH: &str = "width";
const KEY_HEIGHT: &str = "height";
const KEY_BIT_RATE: &str = "bitrate";
const KEY_BITRATE_MODE: &str = "bitrate-mode";
const KEY_FRAME_RATE: &str = "frame-rate";
const KEY_COLOR_FORMAT: &str = "color-format";
const KEY_COLOR_STANDARD: &str = "color-standard";
const KEY_COLOR_TRANSFER: &str = "color-transfer";
const KEY_COLOR_RANGE: &str = "color-range";
const KEY_I_FRAME_INTERVAL: &str = "i-frame-interval";
const KEY_LATENCY: &str = "latency";
const KEY_LOW_LATENCY: &str = "low-latency";
const KEY_MAX_B_FRAMES: &str = "max-bframes";
const KEY_PRIORITY: &str = "priority";
const KEY_REQUEST_SYNC_FRAME: &str = "request-sync";
const KEY_VIDEO_BITRATE: &str = "video-bitrate";
/// `KEY_VIDEO_QP_MIN` and `KEY_VIDEO_QP_MAX`, Android 12 (API 31): bounds on
/// every frame type's quantizer. An older device ignores keys it does not know.
const KEY_VIDEO_QP_MIN: &str = "video-qp-min";
const KEY_VIDEO_QP_MAX: &str = "video-qp-max";

/// `COLOR_FormatYUV420SemiPlanar`: NV12, a full-size luma plane followed by one
/// interleaved chroma plane. The one raw format every MediaCodec encoder
/// accepts.
const COLOR_FORMAT_NV12: i32 = 21;

/// `BITRATE_MODE_CBR`. A live track is sized by its uplink, not by its content,
/// so a constant rate is what the congestion controller's estimate means.
const BITRATE_MODE_CBR: i32 = 2;

/// `PRIORITY_REALTIME`: this is a live stream, not a file being transcoded.
const PRIORITY_REALTIME: i32 = 0;

// `MediaFormat.COLOR_STANDARD_*` / `COLOR_TRANSFER_*` / `COLOR_RANGE_*`, the
// codes MediaCodec translates into the bitstream's VUI.
const COLOR_STANDARD_BT709: i32 = 1;
const COLOR_STANDARD_BT601_PAL: i32 = 2;
const COLOR_STANDARD_BT601_NTSC: i32 = 4;
const COLOR_STANDARD_BT2020: i32 = 6;
const COLOR_TRANSFER_SDR_VIDEO: i32 = 3;
const COLOR_TRANSFER_ST2084: i32 = 6;
const COLOR_TRANSFER_HLG: i32 = 7;
const COLOR_RANGE_FULL: i32 = 1;
const COLOR_RANGE_LIMITED: i32 = 2;

// `AMEDIACODEC_BUFFER_FLAG_*`, likewise not re-exported by the `ndk` crate.
const FLAG_KEY_FRAME: u32 = 1;
const FLAG_CODEC_CONFIG: u32 = 2;
const FLAG_END_OF_STREAM: u32 = 4;

/// How long each wait for a free input buffer runs before output is collected
/// again. A live capture skips to the newest frame after this encode returns,
/// but output that readies while waiting can be delayed by up to this much.
const INPUT_POLL: Duration = Duration::from_millis(10);

/// Poll for finished output without waiting. [`MediaCodec::encode`] drains on
/// both sides of every submission, so output that isn't ready yet is collected
/// on the next frame; blocking here would spend most of a frame interval waiting
/// for a picture the codec hasn't started.
const OUTPUT_TIMEOUT: Duration = Duration::ZERO;

/// How long each round of a tail drain waits for the next access unit.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

pub(crate) struct MediaCodec {
	session: Session,
	/// What the codec is configured with, to open a fresh one after a flush.
	format: MediaFormat,
	/// Which codec's NAL headers to read, for spotting a keyframe that already
	/// carries its own parameter sets.
	kind: Codec,
	width: usize,
	height: usize,
	framerate: crate::FrameRate,
	/// The parameter sets (SPS/PPS, plus VPS for H.265) as the codec-config
	/// buffer delivered them: Annex-B, ahead of the first picture. Kept because
	/// every keyframe has to carry them for a subscriber joining there.
	parameter_sets: Option<Bytes>,
	/// Frames handed to the codec that haven't come back out, oldest first: the
	/// sample time we gave it paired with the frame's real timestamp. MediaCodec
	/// buffers, so its output is matched against this rather than stamped with
	/// whatever is being fed at the time.
	pending: VecDeque<(i64, Timestamp)>,
	/// The last timestamp paired with an output, reused if the codec ever hands
	/// back more access units than it was fed frames. Repeating a time is far
	/// kinder to a consumer than the jump to zero the alternative would produce.
	last_timestamp: Option<Timestamp>,
	frame_index: i64,
	keyframe: Keyframe,
	/// Access units the codec handed back and `receive` has not popped yet.
	ready: VecDeque<Encoded>,
	/// The quantizer bounds requested in `format`, for [`Applied`].
	qp: Qp,
}

/// Where the encoder is between opening and the end of its stream.
enum Session {
	/// A codec taking frames.
	Open(media_codec::MediaCodec),
	/// A flush took the codec through end of stream and released it, and the next
	/// picture opens a fresh one. Android promises no way back out of end of
	/// stream: Codec2's software AVC encoder (an emulator's) stays there through
	/// both `AMediaCodec_flush` and a stop and restart, dropping the next pictures
	/// and opening with a P-frame.
	Drained,
	/// A drain or a reopen failed, so it takes no more input.
	Ended,
}

impl Session {
	/// The open codec, failing when there is none.
	fn codec(&self) -> Result<&media_codec::MediaCodec, Error> {
		match self {
			Self::Open(codec) => Ok(codec),
			Self::Drained => Err(Error::codec(anyhow::anyhow!(
				"the MediaCodec encoder has no codec open after its flush"
			))),
			Self::Ended => Err(ended()),
		}
	}
}

/// What every call on an encoder whose stream has ended fails with.
fn ended() -> Error {
	Error::codec(anyhow::anyhow!(
		"the MediaCodec encoder has ended its stream and takes no more input"
	))
}

impl MediaCodec {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		// Plain CBR rather than `BITRATE_MODE_CBR_FD` only asks for no frame
		// drops: a vendor's rate control may still drop one.
		if config.frame_drops == FrameDrops::Never {
			return Err(super::refuse_frame_drops(
				NAME,
				"a vendor's rate control may drop frames under CBR",
			));
		}
		let format = encoder_format(config, mime(config.codec)?)?;
		let codec = start(config.codec, &format)?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			width = config.width,
			height = config.height,
			"opened video encoder"
		);
		Ok(Box::new(Self {
			session: Session::Open(codec),
			format,
			kind: config.codec,
			width: config.width as usize,
			height: config.height as usize,
			framerate: config.framerate,
			parameter_sets: None,
			pending: VecDeque::new(),
			last_timestamp: None,
			frame_index: 0,
			keyframe: Keyframe::Idle,
			ready: VecDeque::new(),
			qp: config.qp,
		}))
	}

	/// The codec-side clock for the next frame, in microseconds.
	///
	/// A monotonic index over the configured framerate rather than the frame's
	/// own timestamp: the codec only needs a clock that increases, the real
	/// timestamp rides alongside in `pending`, and this is the value the codec
	/// echoes back on the matching output.
	fn sample_time(&self) -> i64 {
		self.frame_index * i64::from(self.framerate.denominator()) * 1_000_000 / i64::from(self.framerate.numerator())
	}

	/// Ask the codec to make the next picture an IDR.
	fn request_keyframe(codec: &media_codec::MediaCodec) -> Result<(), Error> {
		let mut params = MediaFormat::new();
		params.set_i32(KEY_REQUEST_SYNC_FRAME, 0);
		codec
			.set_parameters(params)
			.map_err(|e| codec_err("request a sync frame", e))
	}

	/// Collect output to free an input buffer rather than silently losing a frame.
	fn submit(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let i420 = frame.surface.to_i420()?;
		let size = I420::len(crate::Size::new(self.width as u32, self.height as u32))?;
		let sample_time = self.sample_time();
		let mut stall = Stall::new(STUCK);
		while !stall.stuck() {
			let codec = self.session.codec()?;
			if let DequeuedInputBufferResult::Buffer(mut buffer) = codec
				.dequeue_input_buffer(INPUT_POLL)
				.map_err(|e| codec_err("dequeue an input buffer", e))?
			{
				// Draining while waiting for this slot may have satisfied the cut.
				let request = self.keyframe.request(cut, sample_time);
				let filled = fill_nv12(buffer.buffer_mut(), &i420, self.width, self.height);
				let prepared = if request.is_some() {
					filled.and_then(|()| Self::request_keyframe(codec))
				} else {
					filled
				};
				if let Err(err) = prepared {
					// Return the slot empty even if the sync request failed.
					codec
						.queue_input_buffer(buffer, 0, 0, sample_time as u64, 0)
						.map_err(|e| codec_err("return an unused input buffer", e))?;
					return Err(err);
				}
				codec
					.queue_input_buffer(buffer, 0, size, sample_time as u64, 0)
					.map_err(|e| codec_err("queue an input buffer", e))?;
				if let Some(request) = request {
					self.keyframe = request;
				}
				self.pending.push_back((sample_time, frame.timestamp));
				self.frame_index += 1;
				return Ok(());
			}
			let drained = self.drain(OUTPUT_TIMEOUT)?;
			stall.waited(INPUT_POLL, drained);
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec is stuck: no input buffer or output in {STUCK:?} with {} frames in flight",
			self.pending.len()
		)))
	}

	/// Queue every access unit the codec has ready, waiting `timeout` on each
	/// round. Only [`Drained::Ended`] says the tail is out rather than still
	/// coming.
	fn drain(&mut self, timeout: Duration) -> Result<Drained, Error> {
		let codec = self.session.codec()?;
		let mut drained = Drained::Nothing;
		loop {
			let taken = match codec
				.dequeue_output_buffer(timeout)
				.map_err(|e| codec_err("dequeue an output buffer", e))?
			{
				DequeuedOutputBufferInfoResult::Buffer(buffer) => {
					let info = *buffer.info();
					let unit = access_unit(&buffer, &info);
					// Released before anything else can fail: the slot belongs to the
					// codec, and an early return still holding it would starve encoding.
					codec
						.release_output_buffer(buffer, false)
						.map_err(|e| codec_err("release an output buffer", e))?;
					Some((info, unit))
				}
				DequeuedOutputBufferInfoResult::TryAgainLater => return Ok(drained),
				// A codec revising its output format or rotating its buffer set says
				// nothing about the bitstream: the parameter sets arrive as a
				// codec-config buffer either way.
				DequeuedOutputBufferInfoResult::OutputFormatChanged
				| DequeuedOutputBufferInfoResult::OutputBuffersChanged => None,
			};
			drained = Drained::Output;
			let Some((info, unit)) = taken else { continue };

			let flags = info.flags();
			if flags & FLAG_CODEC_CONFIG != 0 {
				self.parameter_sets = Some(unit);
			} else if !unit.is_empty() {
				let sample_time = info.presentation_time_us();
				let timestamp = take_timestamp(&mut self.pending, &mut self.last_timestamp, sample_time);
				let keyframe = flags & FLAG_KEY_FRAME != 0;
				self.keyframe.observe(sample_time, keyframe);
				let payload = if keyframe {
					with_parameter_sets(self.parameter_sets.as_ref(), self.kind, unit)
				} else {
					unit
				};
				self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
			}

			if flags & FLAG_END_OF_STREAM != 0 {
				return Ok(Drained::Ended);
			}
		}
	}

	/// Signal end of input and wait the codec's tail out, queueing everything it
	/// was still holding.
	///
	/// The wait is the point. An encoder that buffers won't part with the frames
	/// it holds until it knows no more input is coming, so sweeping whatever
	/// happens to be ready already truncates the stream: that is one access unit
	/// lost per group, and on a live track the frame does not vanish but
	/// reappears ahead of the next group's keyframe.
	fn drain_tail(&mut self) -> Result<(), Error> {
		self.signal_end_of_input()?;

		let mut stall = Stall::new(STUCK);
		while !stall.stuck() {
			let drained = self.drain(DRAIN_TIMEOUT)?;
			if drained == Drained::Ended {
				// Anything still outstanding was discarded by the codec rather than
				// encoded, so it will never be paired with an output.
				self.pending.clear();
				return Ok(());
			}
			stall.waited(DRAIN_TIMEOUT, drained);
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec is stuck: no output or end of stream in {STUCK:?}"
		)))
	}

	/// Queue the empty buffer that marks the end of input.
	///
	/// ByteBuffer mode has no `AMediaCodec_signalEndOfInputStream`: that one is
	/// for a codec fed through a surface.
	fn signal_end_of_input(&mut self) -> Result<(), Error> {
		let sample_time = self.sample_time();
		let mut stall = Stall::new(STUCK);
		while !stall.stuck() {
			let codec = self.session.codec()?;
			let queued = match codec
				.dequeue_input_buffer(INPUT_POLL)
				.map_err(|e| codec_err("dequeue an input buffer", e))?
			{
				DequeuedInputBufferResult::Buffer(buffer) => {
					codec
						.queue_input_buffer(buffer, 0, 0, sample_time as u64, FLAG_END_OF_STREAM)
						.map_err(|e| codec_err("queue end of stream", e))?;
					true
				}
				DequeuedInputBufferResult::TryAgainLater => false,
			};
			if queued {
				return Ok(());
			}
			// Every input buffer is still with the codec; collecting its output is
			// what frees one.
			let drained = self.drain(OUTPUT_TIMEOUT)?;
			stall.waited(INPUT_POLL, drained);
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec is stuck: no input buffer for the end of stream, or output, in {STUCK:?}"
		)))
	}
}

impl Backend for MediaCodec {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		if let Session::Drained = self.session {
			self.session = match start(self.kind, &self.format) {
				Ok(codec) => Session::Open(codec),
				Err(err) => {
					self.session = Session::Ended;
					return Err(err);
				}
			};
		}
		// Collect whatever the codec finished while the caller was elsewhere, so
		// the input buffer asked for below isn't stuck behind an output nobody
		// picked up.
		self.drain(OUTPUT_TIMEOUT)?;
		self.submit(frame, cut)?;
		self.drain(OUTPUT_TIMEOUT)?;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		if let Session::Ended = self.session {
			return Err(ended());
		}
		// Every frame fed has already come back out, so there is no tail to wait
		// for and no reason to cycle the codec through end of stream. This is the
		// common case: the format asks for a one-frame pipeline. A drained session
		// has nothing pending either.
		if self.pending.is_empty() {
			return Ok(());
		}

		let tail = self.drain_tail();
		// Whatever the codec still held goes with it, so none of it will be paired
		// with an output.
		self.pending.clear();
		self.keyframe = Keyframe::Idle;
		// Released either way, since end of input leaves it refusing more, a drain
		// cut short included. A codec whose drain failed gets no successor.
		self.session = match tail {
			Ok(()) => Session::Drained,
			Err(_) => Session::Ended,
		};
		tail
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// Settable on a live codec and applied without an IDR, which is what the
		// rate control loop wants. The NDK does warn that a parameter change may
		// silently fail to apply, and nothing in the API distinguishes that from
		// one that took, so a device that ignores this reports success.
		let bitrate = clamp_i32(bitrate);
		match &self.session {
			Session::Open(codec) => {
				let mut params = MediaFormat::new();
				params.set_i32(KEY_VIDEO_BITRATE, bitrate);
				codec
					.set_parameters(params)
					.map_err(|e| codec_err("set the bitrate", e))?;
			}
			Session::Drained => {}
			Session::Ended => return Err(ended()),
		}
		// Only once accepted: it is also what a codec reopened after a flush starts at.
		self.format.set_i32(KEY_BIT_RATE, bitrate);
		Ok(())
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		// Hints an older device drops silently, and the NDK does not say which.
		// Frame drops stay allowed: open refuses `FrameDrops::Never`.
		let qp = match (self.qp.min, self.qp.max) {
			(Some(min), Some(max)) => format!(", QP {min}-{max} requested"),
			(Some(min), None) => format!(", QP floor {min} requested"),
			(None, Some(max)) => format!(", QP ceiling {max} requested, no floor"),
			(None, None) => String::new(),
		};
		Applied::unconfirmed(format!(
			"low-latency and no-B-frame hints requested, unconfirmed; CBR{qp}"
		))
	}
}

/// The quantizer floor to request: [`Qp::min`], or 0 under a ceiling alone.
///
/// A ceiling below the codec's own floor has to pull it down, and the NDK
/// cannot read that floor before the codec is configured, so a ceiling alone
/// asks for no lower bound rather than leave a floor above it. Under CBR the
/// codec aims at the bitrate either way.
fn requested_floor(qp: Qp) -> Option<u8> {
	qp.min.or(qp.max.map(|_| 0))
}

/// The MIME type MediaCodec names `codec` by.
fn mime(codec: Codec) -> Result<&'static str, Error> {
	// backend::open only routes codecs this backend advertises, so the match is
	// exhaustive; a new Codec variant won't compile here until it's handled.
	match codec {
		Codec::H264 => Ok(MIME_H264),
		Codec::H265 => Ok(MIME_H265),
		Codec::Av1 => Err(super::refuse_codec(NAME, codec)),
	}
}

/// Create, configure, and start the device's preferred encoder for `codec`.
fn start(codec: Codec, format: &MediaFormat) -> Result<media_codec::MediaCodec, Error> {
	let mime = mime(codec)?;
	let encoder = media_codec::MediaCodec::from_encoder_type(mime)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("no MediaCodec encoder for {mime}")))?;
	encoder
		.configure(format, None, MediaCodecDirection::Encoder)
		.map_err(|e| codec_err("configure", e))?;
	encoder.start().map_err(|e| codec_err("start", e))?;
	Ok(encoder)
}

/// The `AMediaFormat` describing what we want encoded and how.
fn encoder_format(config: &Config, mime: &str) -> Result<MediaFormat, Error> {
	let mut format = MediaFormat::new();
	format.set_str(KEY_MIME, mime);
	format.set_i32(KEY_WIDTH, config.width as i32);
	format.set_i32(KEY_HEIGHT, config.height as i32);
	format.set_i32(KEY_COLOR_FORMAT, COLOR_FORMAT_NV12);
	format.set_i32(KEY_BIT_RATE, clamp_i32(config.resolved_bitrate().as_bps()));
	format.set_i32(KEY_BITRATE_MODE, BITRATE_MODE_CBR);
	format.set_i32(KEY_FRAME_RATE, config.framerate.rounded() as i32);
	format.set_i32(KEY_PRIORITY, PRIORITY_REALTIME);
	// MediaCodec takes the keyframe interval in seconds rather than frames, and
	// reads it as a float, so a sub-second GOP survives instead of rounding to
	// zero (which would mean an IDR on every frame).
	format.set_f32(KEY_I_FRAME_INTERVAL, config.effective_join().as_secs_f32());
	// Ask for the shortest pipeline the device offers: output a frame after
	// input, and no B-frames, whose reorder delay a live track has no use for.
	// Both are hints an older device drops, which is why `flush` still drains the
	// tail properly rather than assuming there is never one.
	format.set_i32(KEY_LATENCY, 1);
	format.set_i32(KEY_LOW_LATENCY, 1);
	format.set_i32(KEY_MAX_B_FRAMES, 0);
	// Quantizer bounds are requests too: a codec may ignore them, and none
	// reports whether it did.
	if let Some(min) = requested_floor(config.qp) {
		format.set_i32(KEY_VIDEO_QP_MIN, min.into());
	}
	if let Some(max) = config.qp.max {
		format.set_i32(KEY_VIDEO_QP_MAX, max.into());
	}

	// State the color space so the encoder writes it into the bitstream's VUI and
	// a decoder doesn't fall back to guessing it from the frame height. A color
	// standard names primaries and matrix together, so a pair it has no standard
	// for is refused rather than signalled as its nearest neighbour.
	let color = config.resolved_color();
	let standard = match (color.primaries, color.matrix) {
		(Primaries::Bt709, Matrix::Bt709) => COLOR_STANDARD_BT709,
		(Primaries::Bt470bg, Matrix::Bt601) => COLOR_STANDARD_BT601_PAL,
		(Primaries::Smpte170m, Matrix::Bt601) => COLOR_STANDARD_BT601_NTSC,
		(Primaries::Bt2020, Matrix::Bt2020) => COLOR_STANDARD_BT2020,
		_ => {
			return Err(Error::Unsupported(format!(
				"MediaCodec has no color standard for {:?} primaries with the {:?} matrix",
				color.primaries, color.matrix
			)));
		}
	};
	let transfer = match color.transfer {
		Transfer::Bt709 => COLOR_TRANSFER_SDR_VIDEO,
		Transfer::Pq => COLOR_TRANSFER_ST2084,
		Transfer::Hlg => COLOR_TRANSFER_HLG,
	};
	format.set_i32(KEY_COLOR_STANDARD, standard);
	format.set_i32(KEY_COLOR_TRANSFER, transfer);
	format.set_i32(
		KEY_COLOR_RANGE,
		match color.range {
			Range::Limited => COLOR_RANGE_LIMITED,
			Range::Full => COLOR_RANGE_FULL,
		},
	);
	Ok(format)
}

/// Write `i420` into a MediaCodec input buffer as tightly packed NV12.
///
/// # Errors
///
/// Fails when the codec's buffer is smaller than one picture, which is the
/// device disagreeing with the geometry it was configured with rather than
/// anything a caller can fix.
fn fill_nv12(buffer: &mut [MaybeUninit<u8>], i420: &I420, width: usize, height: usize) -> Result<(), Error> {
	let luma_len = width * height;
	let needed = luma_len + luma_len / 2;
	if buffer.len() < needed {
		return Err(Error::codec(anyhow::anyhow!(
			"MediaCodec input buffer is {} bytes, needs {needed} for {width}x{height} NV12",
			buffer.len()
		)));
	}

	let (luma, chroma) = buffer[..needed].split_at_mut(luma_len);
	// Y is already the plane MediaCodec wants, byte for byte.
	// SAFETY: `luma` is exactly `luma_len` bytes by the split above, and
	// `i420.y()` is `i420.width() * i420.height()`, which equals `luma_len`
	// because `Encoder::encode` rejects any frame whose size differs from the
	// config this codec was opened with. They are distinct allocations (a codec
	// input buffer and our own frame), and `MaybeUninit<u8>` shares the layout of
	// `u8`, so copying initialized bytes over it is what initializes it.
	unsafe {
		std::ptr::copy_nonoverlapping(i420.y().as_ptr(), luma.as_mut_ptr().cast::<u8>(), luma_len);
	}

	// NV12 interleaves the two chroma planes into one.
	for ((pair, u), v) in chroma.as_chunks_mut::<2>().0.iter_mut().zip(i420.u()).zip(i420.v()) {
		pair[0].write(*u);
		pair[1].write(*v);
	}
	Ok(())
}

/// The valid bytes of an output buffer.
///
/// `BufferInfo` delimits the access unit inside a buffer that is usually larger,
/// and a codec reporting a window outside its own buffer is clamped rather than
/// panicking a slice. An empty one is not read at all: it is a marker rather
/// than a picture (the end-of-stream buffer is one), and asking the NDK for the
/// bytes of a buffer it has none for panics rather than returning an error.
fn access_unit(buffer: &OutputBuffer<'_>, info: &BufferInfo) -> Bytes {
	if info.size() <= 0 {
		return Bytes::new();
	}

	let bytes = buffer.buffer();
	let start = (info.offset().max(0) as usize).min(bytes.len());
	let end = start.saturating_add(info.size().max(0) as usize).min(bytes.len());
	Bytes::copy_from_slice(&bytes[start..end])
}

/// Wrap an NDK media error, naming the call that produced it.
fn codec_err(what: &str, error: MediaError) -> Error {
	Error::codec(anyhow::anyhow!("failed to {what} on the MediaCodec encoder: {error}"))
}

fn clamp_i32(value: u64) -> i32 {
	value.min(i32::MAX as u64) as i32
}

#[cfg(test)]
mod test;

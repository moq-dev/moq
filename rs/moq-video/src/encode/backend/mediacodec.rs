//! Hardware H.264 / H.265 backend via Android MediaCodec (`AMediaCodec`).
//!
//! Runs the codec synchronously, taking each picture through whichever input
//! suits it. A CPU frame is written into a dequeued input buffer as NV12. A GPU
//! frame (`Surface::HardwareBuffer`, from camera capture or the MediaCodec
//! decoder) is drawn into the codec's input surface instead (see [`gl`]), which
//! scales it on the way and never reads it back to the CPU. The codec is
//! configured for one input or the other, so a frame of the other kind ends the
//! current codec's stream and opens one that takes it; a capture or a transcode
//! settles on one kind from its first frame. Either way the finished access
//! units are drained back out. MediaCodec emits Annex-B, which is what the matching catalog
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

use bytes::{BufMut, Bytes, BytesMut};
use moq_net::Timestamp;
use ndk::media::media_codec::{
	self, BufferInfo, DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodecDirection, OutputBuffer,
};
use ndk::media::media_format::MediaFormat;
use ndk::media_error::MediaError;

use ndk::native_window::NativeWindow;

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Qp};
use super::{Backend, Encoded};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::frame::android::HardwareBuffer;
use crate::{Error, Frame, I420, Size, Surface};

mod gl;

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

/// `COLOR_FormatSurface`: the codec reads its pictures from an input surface.
const COLOR_FORMAT_SURFACE: i32 = 0x7F00_0789;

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

/// How long to wait for a free input buffer, with frames in flight, before
/// dropping the frame. A codec that has not freed one within about a third of a
/// frame interval at 30 fps is backed up behind its own output, and a live
/// encoder that blocks instead builds latency it can never give back.
const INPUT_TIMEOUT: Duration = Duration::from_millis(10);

/// How long to wait for an input buffer with nothing in flight before calling
/// the codec wedged: the same second a tail drain gives it.
const IDLE_INPUT_TIMEOUT: Duration = Duration::from_secs(1);

/// Poll for finished output without waiting. [`MediaCodec::encode`] drains on
/// both sides of every submission, so output that isn't ready yet is collected
/// on the next frame; blocking here would spend most of a frame interval waiting
/// for a picture the codec hasn't started.
const OUTPUT_TIMEOUT: Duration = Duration::ZERO;

/// How long each round of a tail drain waits for the next access unit.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

/// How many rounds a tail drain runs before giving up on an end-of-stream that
/// never arrives, so a wedged codec fails the group rather than the process.
const DRAIN_ROUNDS: u32 = 20;

pub(crate) struct MediaCodec {
	session: Session,
	/// The input surface GPU frames are drawn into, made by the first one and
	/// kept for every codec after it. Declared after `session` so a codec
	/// detaches from it before it goes.
	surface: Option<gl::Input>,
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
	/// Set while an IDR the caller asked for is owed, until a picture is accepted.
	keyframe_pending: bool,
	/// Access units the codec handed back and `receive` has not popped yet.
	ready: VecDeque<Encoded>,
	/// The quantizer bounds requested in `format`, for [`Applied`].
	qp: Qp,
}

/// Where the encoder is between opening and the end of its stream.
enum Session {
	/// A codec taking frames through `Input`.
	Open(media_codec::MediaCodec, Input),
	/// A flush took the codec through end of stream and released it, or a frame
	/// of the other kind retired it, and the next picture opens a fresh one.
	/// Android promises no way back out of end of stream: Codec2's software AVC
	/// encoder (an emulator's) stays there through both `AMediaCodec_flush` and a
	/// stop and restart, dropping the next pictures and opening with a P-frame.
	Drained,
	/// A drain or a reopen failed, so it takes no more input.
	Ended,
}

/// How a codec takes its pictures, fixed when it is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
	/// CPU NV12 written into its input buffers.
	Buffers,
	/// GPU pictures drawn into its input surface.
	Surface,
}

impl Input {
	/// The input a frame in `surface` goes through.
	fn of(surface: &Surface) -> Self {
		match surface {
			Surface::HardwareBuffer(_) => Self::Surface,
			_ => Self::Buffers,
		}
	}
}

impl Session {
	/// The open codec, failing when there is none.
	fn codec(&self) -> Result<&media_codec::MediaCodec, Error> {
		match self {
			Self::Open(codec, _) => Ok(codec),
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
		// Opened on input buffers, so a device that cannot encode the config at all
		// fails here, where selection can move on. A first frame on the GPU
		// reconfigures it before anything is fed.
		let format = encoder_format(config, mime(config.codec))?;
		let codec = start(config.codec, &format, None)?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			width = config.width,
			height = config.height,
			"opened video encoder"
		);
		Ok(Box::new(Self {
			session: Session::Open(codec, Input::Buffers),
			surface: None,
			format,
			kind: config.codec,
			width: config.width as usize,
			height: config.height as usize,
			framerate: config.framerate,
			parameter_sets: None,
			pending: VecDeque::new(),
			last_timestamp: None,
			frame_index: 0,
			keyframe_pending: false,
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
	fn request_keyframe(&self) -> Result<(), Error> {
		let mut params = MediaFormat::new();
		params.set_i32(KEY_REQUEST_SYNC_FRAME, 0);
		self.session
			.codec()?
			.set_parameters(params)
			.map_err(|e| codec_err("request a sync frame", e))
	}

	/// Hand one frame to the codec through the input it was opened for.
	fn submit(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		if cut {
			// Keep the request pending until a frame is actually accepted. A full
			// codec queue drops this input, but the next submitted picture still has
			// to open the group with an IDR.
			self.keyframe_pending = true;
			self.request_keyframe()?;
		}

		let submitted = match &frame.surface {
			Surface::HardwareBuffer(buffer) => self.draw(buffer)?,
			surface => self.write(surface)?,
		};
		if !submitted {
			tracing::debug!(encoder = NAME, "no input buffer available, dropping a frame");
			return Ok(());
		}

		self.pending.push_back((self.sample_time(), frame.timestamp));
		self.frame_index += 1;
		self.keyframe_pending = false;
		Ok(())
	}

	/// Draw a GPU frame into the input surface. Never drops it: queuing waits for
	/// the codec to free a buffer instead (see [`gl::Input::draw`]).
	fn draw(&mut self, buffer: &HardwareBuffer) -> Result<bool, Error> {
		// The codec echoes this back in microseconds, so it pairs with `pending`
		// exactly as an input buffer's sample time does.
		let nanos = self.sample_time().saturating_mul(1_000);
		let surface = self
			.surface
			.as_mut()
			.ok_or_else(|| Error::codec(anyhow::anyhow!("the MediaCodec encoder has no input surface open")))?;
		surface.draw(buffer, nanos)?;
		Ok(true)
	}

	/// Write a CPU frame into a free input buffer, dropping it if the codec is
	/// backed up behind frames already in flight.
	fn write(&mut self, surface: &Surface) -> Result<bool, Error> {
		let i420 = surface.to_i420()?;
		let size = I420::len(Size::new(self.width as u32, self.height as u32))?;
		let sample_time = self.sample_time();

		// With nothing in flight the codec owes no output, so a missing input buffer
		// is not backpressure but a codec that has just started or flushed and not
		// handed its buffers out yet, which can take longer than `INPUT_TIMEOUT` on a
		// loaded device. Dropping the frame there would relieve nothing, and a lone
		// frame followed by a flush would encode to nothing at all.
		let idle = self.pending.is_empty();
		let timeout = if idle { IDLE_INPUT_TIMEOUT } else { INPUT_TIMEOUT };

		let codec = self.session.codec()?;
		let submitted = match codec
			.dequeue_input_buffer(timeout)
			.map_err(|e| codec_err("dequeue an input buffer", e))?
		{
			DequeuedInputBufferResult::Buffer(mut buffer) => {
				if let Err(err) = fill_nv12(buffer.buffer_mut(), &i420, self.width, self.height) {
					// Handed back empty: a dequeued buffer the codec never gets back is
					// one fewer for the rest of the stream.
					codec
						.queue_input_buffer(buffer, 0, 0, sample_time as u64, 0)
						.map_err(|e| codec_err("return an unused input buffer", e))?;
					return Err(err);
				}
				codec
					.queue_input_buffer(buffer, 0, size, sample_time as u64, 0)
					.map_err(|e| codec_err("queue an input buffer", e))?;
				true
			}
			DequeuedInputBufferResult::TryAgainLater if idle => {
				return Err(Error::codec(anyhow::anyhow!(
					"MediaCodec handed out no input buffer within {IDLE_INPUT_TIMEOUT:?} with nothing in flight"
				)));
			}
			// Every input buffer is still with the codec, which means it is behind
			// on encoding rather than on anything we can hand it. Drop the frame:
			// the drain around this call is what frees a buffer for the next one.
			DequeuedInputBufferResult::TryAgainLater => false,
		};
		Ok(submitted)
	}

	/// Queue every access unit the codec has ready, waiting `timeout` on each
	/// round. Returns whether it reported end of stream, which is the only thing
	/// that says the tail is out rather than still coming.
	fn drain(&mut self, timeout: Duration) -> Result<bool, Error> {
		let codec = self.session.codec()?;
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
				DequeuedOutputBufferInfoResult::TryAgainLater => return Ok(false),
				// A codec revising its output format or rotating its buffer set says
				// nothing about the bitstream: the parameter sets arrive as a
				// codec-config buffer either way.
				DequeuedOutputBufferInfoResult::OutputFormatChanged
				| DequeuedOutputBufferInfoResult::OutputBuffersChanged => None,
			};
			let Some((info, unit)) = taken else { continue };

			let flags = info.flags();
			if flags & FLAG_CODEC_CONFIG != 0 {
				self.parameter_sets = Some(unit);
			} else if !unit.is_empty() {
				let timestamp =
					take_timestamp(&mut self.pending, &mut self.last_timestamp, info.presentation_time_us());
				let keyframe = flags & FLAG_KEY_FRAME != 0;
				let payload = if keyframe {
					with_parameter_sets(self.parameter_sets.as_ref(), self.kind, unit)
				} else {
					unit
				};
				self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
			}

			if flags & FLAG_END_OF_STREAM != 0 {
				return Ok(true);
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

		for _ in 0..DRAIN_ROUNDS {
			if self.drain(DRAIN_TIMEOUT)? {
				// Anything still outstanding was discarded by the codec rather than
				// encoded, so it will never be paired with an output.
				self.pending.clear();
				return Ok(());
			}
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec did not reach end of stream within {:?}",
			DRAIN_TIMEOUT * DRAIN_ROUNDS
		)))
	}

	/// Mark the end of input: `AMediaCodec_signalEndOfInputStream` on a codec fed
	/// through its surface, or else an empty buffer flagged end of stream, since
	/// that call is for a surface alone.
	fn signal_end_of_input(&mut self) -> Result<(), Error> {
		if let Session::Open(codec, Input::Surface) = &self.session {
			return codec
				.set_signal_end_of_input_stream()
				.map_err(|e| codec_err("signal end of input", e));
		}
		let sample_time = self.sample_time();
		for _ in 0..DRAIN_ROUNDS {
			let codec = self.session.codec()?;
			let queued = match codec
				.dequeue_input_buffer(INPUT_TIMEOUT)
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
			self.drain(OUTPUT_TIMEOUT)?;
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec never freed an input buffer for the end of stream"
		)))
	}

	/// Retire a codec configured for the other input than `input`: drain its tail
	/// if it holds one, as a flush does, then release it so the next picture opens
	/// a fresh codec.
	fn retire_unless(&mut self, input: Input) -> Result<(), Error> {
		let Session::Open(_, open) = &self.session else {
			return Ok(());
		};
		if *open == input {
			return Ok(());
		}
		tracing::debug!(encoder = NAME, from = ?open, to = ?input, "switching the encoder's input");
		self.flush()?;
		// A flush with nothing in flight leaves the codec open, owing nothing.
		if let Session::Open(..) = self.session {
			self.session = Session::Drained;
		}
		Ok(())
	}

	/// Open a fresh codec taking pictures through `input`.
	fn reopen(&mut self, input: Input) -> Result<(), Error> {
		let codec = match input {
			Input::Buffers => {
				self.format.set_i32(KEY_COLOR_FORMAT, COLOR_FORMAT_NV12);
				start(self.kind, &self.format, None)?
			}
			Input::Surface => {
				self.format.set_i32(KEY_COLOR_FORMAT, COLOR_FORMAT_SURFACE);
				match &self.surface {
					Some(surface) => start(self.kind, &self.format, Some(surface.window()))?,
					// The first: the surface is drawn into only once a codec has
					// attached to it and sized its buffers.
					None => {
						let window = media_codec::MediaCodec::create_persistent_input_surface()
							.map_err(|e| codec_err("create a persistent input surface", e))?;
						let codec = start(self.kind, &self.format, Some(&window))?;
						let size = Size::new(self.width as u32, self.height as u32);
						self.surface = Some(gl::Input::new(window, size)?);
						codec
					}
				}
			}
		};
		self.session = Session::Open(codec, input);
		Ok(())
	}
}

impl Backend for MediaCodec {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let input = Input::of(&frame.surface);
		self.retire_unless(input)?;
		if let Session::Drained = self.session
			&& let Err(err) = self.reopen(input)
		{
			self.session = Session::Ended;
			return Err(err);
		}
		// Collect whatever the codec finished while the caller was elsewhere, so
		// the input buffer asked for below isn't stuck behind an output nobody
		// picked up.
		self.drain(OUTPUT_TIMEOUT)?;
		self.submit(frame, cut || self.keyframe_pending)?;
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
			Session::Open(codec, _) => {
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

	/// A GPU frame scales in the draw into the input surface.
	fn scales(&self, surface: &Surface) -> bool {
		matches!(surface, Surface::HardwareBuffer(_))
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
fn mime(codec: Codec) -> &'static str {
	// backend::open only routes codecs this backend advertises, so the match is
	// exhaustive; a new Codec variant won't compile here until it's handled.
	match codec {
		Codec::H264 => MIME_H264,
		Codec::H265 => MIME_H265,
	}
}

/// Create, configure, and start the device's preferred encoder for `codec`,
/// reading from `surface`, a persistent input surface, when there is one.
fn start(codec: Codec, format: &MediaFormat, surface: Option<&NativeWindow>) -> Result<media_codec::MediaCodec, Error> {
	let mime = mime(codec);
	let encoder = media_codec::MediaCodec::from_encoder_type(mime)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("no MediaCodec encoder for {mime}")))?;
	encoder
		.configure(format, None, MediaCodecDirection::Encoder)
		.map_err(|e| codec_err("configure", e))?;
	if let Some(surface) = surface {
		encoder
			.set_input_surface(surface)
			.map_err(|e| codec_err("attach the input surface", e))?;
	}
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

/// The timestamp of the frame an output belongs to, found by the sample time the
/// codec echoed back and removed from `pending`.
///
/// Falls back to the oldest frame still outstanding when the sample time matches
/// nothing: the encoder emits access units in the order it was fed (low latency,
/// no reordering), so oldest-first is the right pairing, and dropping the packet
/// or stamping it with the wrong frame would both be worse.
fn take_timestamp(
	pending: &mut VecDeque<(i64, Timestamp)>,
	last: &mut Option<Timestamp>,
	sample_time: i64,
) -> Timestamp {
	// `remove` rather than `pop_front`: without reordering these coincide, but a
	// codec that did reorder would otherwise pair every later packet wrongly.
	let matched = match pending.iter().position(|(fed, _)| *fed == sample_time) {
		Some(index) => pending.remove(index),
		None => {
			let oldest = pending.pop_front();
			if oldest.is_some() {
				tracing::debug!(sample_time, "encoder output did not match a fed sample time");
			}
			oldest
		}
	};

	match matched {
		Some((_, timestamp)) => {
			*last = Some(timestamp);
			timestamp
		}
		// Nothing outstanding: the codec produced more access units than it was fed
		// frames, which shouldn't happen. Repeat the last frame's time so the
		// stream keeps flowing in order rather than jumping backwards.
		None => {
			tracing::warn!("encoder produced output with no frame outstanding");
			last.unwrap_or(Timestamp::ZERO)
		}
	}
}

/// A keyframe with the parameter sets in front of it, so a subscriber joining
/// there can decode without having seen the codec-config buffer.
///
/// Left alone when the codec already prepended them itself, which some devices
/// do whether or not they were asked.
fn with_parameter_sets(sets: Option<&Bytes>, codec: Codec, unit: Bytes) -> Bytes {
	let Some(sets) = sets else { return unit };
	if opens_with_parameter_set(&unit, codec) {
		return unit;
	}
	let mut out = BytesMut::with_capacity(sets.len() + unit.len());
	out.put_slice(sets);
	out.put_slice(&unit);
	out.freeze()
}

/// Whether an Annex-B access unit opens with a parameter set: an H.264 SPS
/// (type 7), or an H.265 VPS or SPS (types 32 and 33).
fn opens_with_parameter_set(unit: &[u8], codec: Codec) -> bool {
	let header = match unit {
		[0, 0, 0, 1, header, ..] | [0, 0, 1, header, ..] => *header,
		_ => return false,
	};
	match codec {
		Codec::H265 => matches!((header >> 1) & 0x3f, 32 | 33),
		_ => header & 0x1f == 7,
	}
}

/// Wrap an NDK media error, naming the call that produced it.
fn codec_err(what: &str, error: MediaError) -> Error {
	Error::codec(anyhow::anyhow!("failed to {what} on the MediaCodec encoder: {error}"))
}

fn clamp_i32(value: u64) -> i32 {
	value.min(i32::MAX as u64) as i32
}

#[cfg(test)]
mod tests {
	use super::*;

	const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e];
	const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84];

	fn timestamp(micros: u64) -> Timestamp {
		Timestamp::from_micros(micros).unwrap()
	}

	#[test]
	fn a_keyframe_without_parameter_sets_gets_them() {
		let sets = Bytes::from_static(SPS);
		let unit = Bytes::from_static(IDR);
		let out = with_parameter_sets(Some(&sets), Codec::H264, unit);
		assert_eq!(&out[..SPS.len()], SPS);
		assert_eq!(&out[SPS.len()..], IDR);
	}

	#[test]
	fn a_keyframe_that_already_carries_them_is_left_alone() {
		let sets = Bytes::from_static(SPS);
		let mut unit = Vec::from(SPS);
		unit.extend_from_slice(IDR);
		let unit = Bytes::from(unit);

		let out = with_parameter_sets(Some(&sets), Codec::H264, unit.clone());
		assert_eq!(out, unit);
	}

	#[test]
	fn h265_parameter_sets_are_recognized_by_their_own_header() {
		// A two-byte H.265 header: VPS is type 32, an IDR_W_RADL slice type 19.
		let vps = [0, 0, 0, 1, 0x40, 0x01];
		let idr = [0, 0, 0, 1, 0x26, 0x01];
		assert!(opens_with_parameter_set(&vps, Codec::H265));
		assert!(!opens_with_parameter_set(&idr, Codec::H265));
	}

	#[test]
	fn output_is_paired_with_the_frame_it_was_encoded_from() {
		let mut pending = VecDeque::from(vec![(0, timestamp(1_000)), (33_333, timestamp(34_333))]);
		let mut last = None;

		// The codec is a frame behind, so the first output carries the first
		// frame's sample time while the second frame is already in.
		assert_eq!(take_timestamp(&mut pending, &mut last, 0), timestamp(1_000));
		assert_eq!(take_timestamp(&mut pending, &mut last, 33_333), timestamp(34_333));
		assert!(pending.is_empty());
	}

	#[test]
	fn an_unmatched_sample_time_falls_back_to_the_oldest_frame() {
		let mut pending = VecDeque::from(vec![(0, timestamp(1_000))]);
		let mut last = None;
		assert_eq!(take_timestamp(&mut pending, &mut last, 12_345), timestamp(1_000));

		// Nothing outstanding: repeat rather than jump back to zero.
		assert_eq!(take_timestamp(&mut pending, &mut last, 12_345), timestamp(1_000));
	}

	/// The format asks for exactly the bounds the config sets, a floor of 0
	/// under a ceiling alone, and none when it sets none, so the codec keeps
	/// its own.
	#[test]
	fn the_qp_bounds_reach_the_format() {
		for qp in [
			Qp::default(),
			Qp::default().with_min(24),
			Qp::default().with_max(34),
			Qp::default().with_min(24).with_max(34),
		] {
			let config = Config {
				qp,
				..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
			};
			let format = encoder_format(&config, MIME_H264).unwrap();
			let floor = qp.min.or(qp.max.map(|_| 0));
			assert_eq!(format.i32(KEY_VIDEO_QP_MIN), floor.map(i32::from), "{qp:?}");
			assert_eq!(format.i32(KEY_VIDEO_QP_MAX), qp.max.map(i32::from), "{qp:?}");
		}
	}

	/// A ceiling sharpens a still, detailed picture's periodic keyframe on a
	/// codec that honors it. Reported rather than asserted: the bounds are
	/// requests a codec may ignore.
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn a_qp_ceiling_requests_a_sharper_keyframe() {
		use super::super::test_util::still_keyframe;
		crate::frame::android::binder_thread_pool();

		let at = |qp| Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			qp,
			..Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())
		};
		let (held, _) = still_keyframe(&at(Qp::default())).expect("a MediaCodec encoder");
		let (sharp, controls) = still_keyframe(&at(Qp::default().with_max(34))).expect("a MediaCodec encoder");
		assert!(controls.contains("QP ceiling 34 requested"), "{controls}");
		eprintln!("second keyframe: {held} bytes without a ceiling, {sharp} with QP 34 requested");
	}

	/// MediaCodec refuses `FrameDrops::Never`, so `Auto` opens openh264 instead
	/// and `Hardware` fails naming the refusal.
	#[cfg(feature = "openh264")]
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn ruling_out_frame_drops_falls_past_mediacodec() {
		use crate::encode::{Backend as Choice, Encoder};
		crate::frame::android::binder_thread_pool();

		let never = |backend| Config {
			backend,
			frame_drops: FrameDrops::Never,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let encoder = Encoder::new(&never(Choice::Auto)).unwrap();
		assert_eq!(encoder.name(), super::super::openh264::NAME);
		assert_eq!(encoder.applied().frame_drops, FrameDrops::Never);

		match Encoder::new(&never(Choice::Hardware)) {
			Err(Error::NoEncoder(reason)) => {
				assert!(reason.contains("mediacodec cannot rule out frame drops"), "{reason}")
			}
			Err(other) => panic!("expected NoEncoder, got {other:?}"),
			Ok(_) => panic!("expected NoEncoder, opened an encoder"),
		}
	}

	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn encodes_a_keyframe_with_parameter_sets_inline() {
		crate::frame::android::binder_thread_pool();
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut backend = MediaCodec::open(&config).expect("a MediaCodec encoder");

		let size = config.size();
		let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
		let frame = Frame::new(timestamp(0), crate::Surface::I420(i420));

		// One frame into a codec that just started, so it lands before the codec may
		// have handed out an input buffer, and it must not be dropped for that.
		let mut encoded = backend.encode_all(&frame, true).unwrap();
		encoded.extend(backend.flush_all().unwrap());
		let first = encoded.first().expect("the only frame was encoded");
		assert!(first.keyframe);
		moq_mux::codec::h264::config(&first.payload).expect("a keyframe carrying its own parameter sets");
	}

	/// The pictures after a flush still encode, and the group cut after it opens
	/// with a keyframe. That holds whether the flush drained a held frame through
	/// end of stream, reopening the codec, or found nothing held and skipped it.
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn encodes_again_after_a_flush() {
		crate::frame::android::binder_thread_pool();
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut backend = MediaCodec::open(&config).expect("a MediaCodec encoder");

		let size = config.size();
		let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
		// Each run is a group, cut at its first frame, as a publisher flushing at
		// group boundaries does.
		let mut run = |frames: std::ops::Range<u64>| {
			let mut encoded = Vec::new();
			let start = frames.start;
			for index in frames {
				let frame = Frame::new(timestamp(index * 33_333), crate::Surface::I420(i420.clone()));
				encoded.extend(backend.encode_all(&frame, index == start).unwrap());
			}
			encoded.extend(backend.flush_all().unwrap());
			encoded
		};

		// The encoder may drop a picture when no input buffer frees in time, so
		// count none exactly; a codec stuck at end of stream encodes nothing.
		assert!(!run(0..5).is_empty(), "nothing encoded before the flush");
		let after = run(5..10);
		let first = after.first().expect("nothing encoded after the flush");
		assert!(first.keyframe, "the group after a flush opens with a keyframe");
		assert!(after.iter().all(|unit| unit.timestamp >= timestamp(5 * 33_333)));
	}
}

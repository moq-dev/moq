//! Raw-video publishing via [`moq_video`].
//!
//! Sibling to [`audio`](crate::audio)'s producer, and the video counterpart to
//! [`media::MoqMediaTrackProducer`](crate::media::MoqMediaTrackProducer): that one
//! takes already-encoded frames, this one takes raw pictures and runs the H.264
//! / H.265 encode inside the FFI boundary (VideoToolbox on macOS and iOS, Media
//! Foundation on Windows, MediaCodec on Android, NVENC, VAAPI, or V4L2 on Linux, and
//! openh264 as the software fallback; no ffmpeg). Software H.264 decode is kodecs-h264.
//!
//! Pixel format, resolution, and framerate are fixed at publish time via
//! [`MoqVideoEncoderInput`], so each [`MoqVideoFrame`] carries only pixels and a
//! timestamp.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::bandwidth::{MoqAllocator, MoqReservation};
use crate::consumer::MoqBroadcastConsumer;
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Poisonable, panic_error};
use crate::media::MoqTimestamp;

/// A CPU pixel layout: what [`MoqVideoProducer::write`] is fed, and what
/// [`MoqVideoDecodedFrame::pixels`] converts to.
///
/// An immutable object so adding a layout later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqVideoPixelFormat(PixelFormat);

/// The layouts [`MoqVideoPixelFormat`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PixelFormat {
	I420,
	Rgba,
}

#[uniffi::export]
impl MoqVideoPixelFormat {
	/// Tightly-packed planar I420: Y, then U, then V, no row padding
	/// (`width * height * 3 / 2` bytes).
	#[uniffi::constructor]
	pub fn i420() -> Arc<Self> {
		Arc::new(Self(PixelFormat::I420))
	}

	/// Tightly-packed RGBA, `width * height * 4` bytes, no row padding.
	#[uniffi::constructor]
	pub fn rgba() -> Arc<Self> {
		Arc::new(Self(PixelFormat::Rgba))
	}

	/// The layout's lowercase name, such as `i420`.
	pub fn name(&self) -> String {
		match self.0 {
			PixelFormat::I420 => "i420",
			PixelFormat::Rgba => "rgba",
		}
		.to_string()
	}
}

/// How to interpret one caller-supplied picture, fixed at open.
#[derive(Clone, Copy)]
struct Layout {
	format: PixelFormat,
	size: moq_video::Size,
	color: moq_video::Color,
}

impl Layout {
	fn new(input: &MoqVideoEncoderInput, config: &moq_video::encode::Config) -> Self {
		let size = config.size();
		Self {
			format: input.format.0,
			size,
			color: config.color.unwrap_or_else(|| moq_video::Color::infer(size)),
		}
	}

	/// Wrap one picture of `size` in this layout, refusing a buffer of any other length.
	///
	/// I420 is wrapped in place; RGBA converts on the blocking pool, since a large frame takes
	/// milliseconds that would stall an async worker.
	async fn surface(self, data: Vec<u8>) -> Result<moq_video::Surface, MoqError> {
		let Self { format, size, color } = self;
		let pixels = match format {
			PixelFormat::I420 => moq_video::I420::new(size, data)?.with_color(color),
			PixelFormat::Rgba => {
				// from_rgba accepts padding and trailing bytes. The binding takes exactly one picture.
				let stride = size
					.width
					.checked_mul(4)
					.filter(|&stride| u64::from(stride) * u64::from(size.height) == data.len() as u64)
					.ok_or_else(|| MoqError::Video {
						reason: format!("expected one packed RGBA picture of {size}, got {} bytes", data.len()),
					})?;
				tokio::task::spawn_blocking(move || moq_video::I420::from_rgba(&data, stride, size, color))
					.await
					.map_err(|_| panic_error())??
			}
		};
		Ok(moq_video::Surface::I420(pixels))
	}
}

/// Output video codec.
///
/// Not every codec has a backend on every machine: H.265 and AV1 are hardware-only, so
/// publishing one fails where no hardware encoder is available.
///
/// An immutable object so adding a codec later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqVideoCodec {
	inner: moq_video::encode::Codec,
}

#[uniffi::export]
impl MoqVideoCodec {
	/// H.264 / AVC, published as an `avc3` track.
	#[uniffi::constructor]
	pub fn h264() -> Arc<Self> {
		Arc::new(Self {
			inner: moq_video::encode::Codec::H264,
		})
	}

	/// H.265 / HEVC, published as a `hev1` track.
	#[uniffi::constructor]
	pub fn h265() -> Arc<Self> {
		Arc::new(Self {
			inner: moq_video::encode::Codec::H265,
		})
	}

	/// AV1, published as an `av01` track. Linux only: VA-API, or V4L2 on a Jetson Orin. AV1 cannot
	/// crop, so a size off the hardware's block alignment is refused.
	#[uniffi::constructor]
	pub fn av1() -> Arc<Self> {
		Arc::new(Self {
			inner: moq_video::encode::Codec::Av1,
		})
	}

	/// The codec's lowercase name, such as `h264`.
	pub fn name(&self) -> String {
		self.inner.as_str().to_string()
	}
}

/// A specific encoder or decoder implementation, for when automatic selection picks the
/// wrong one.
///
/// These bindings compile VideoToolbox (macOS, iOS), Media Foundation (Windows),
/// MediaCodec (Android), NVENC/NVDEC, VAAPI, and V4L2 (Linux), and in software OpenH264
/// to encode and kodecs-h264 to decode.
#[derive(Clone, uniffi::Enum)]
pub enum MoqVideoBackend {
	/// Hardware only; fails if none is available. On Android this means
	/// MediaCodec, whichever codec the device prefers, which is a software one on a
	/// device without hardware for it, such as an emulator. A device with no codec
	/// for the stream at all fails.
	Hardware,
	/// Software only, for H.264 only: OpenH264 to encode, kodecs-h264 to decode.
	Software,
	/// A specific backend that moq-ffi compiles: `"videotoolbox"` (macOS, iOS),
	/// `"mediafoundation"` (Windows), `"mediacodec"` (Android), `"vaapi"` / `"v4l2"` /
	/// `"nvenc"` for encoding / `"nvdec"` for decoding (Linux), or in software `"openh264"` for encoding /
	/// `"kodecs-h264"` for decoding.
	/// Naming one this build lacks fails with a no-encoder or no-decoder error.
	Named {
		/// The backend name to open.
		name: String,
	},
}

impl From<MoqVideoBackend> for moq_video::encode::Backend {
	fn from(backend: MoqVideoBackend) -> Self {
		match backend {
			MoqVideoBackend::Hardware => Self::Hardware,
			MoqVideoBackend::Software => Self::Software,
			MoqVideoBackend::Named { name } => Self::Named(name),
		}
	}
}

impl From<MoqVideoBackend> for moq_video::decode::Backend {
	fn from(backend: MoqVideoBackend) -> Self {
		match backend {
			MoqVideoBackend::Hardware => Self::Hardware,
			MoqVideoBackend::Software => Self::Software,
			MoqVideoBackend::Named { name } => Self::Named(name),
		}
	}
}

/// An exact video frame rate in frames per second.
#[derive(Clone, Copy, uniffi::Record)]
pub struct MoqVideoFrameRate {
	/// Frames per second numerator; must be nonzero.
	pub numerator: u32,
	/// Frames per second denominator; must be nonzero.
	pub denominator: u32,
}

impl TryFrom<MoqVideoFrameRate> for moq_video::FrameRate {
	type Error = MoqError;

	fn try_from(rate: MoqVideoFrameRate) -> Result<Self, Self::Error> {
		Self::new(rate.numerator, rate.denominator).map_err(|err| MoqError::Video {
			reason: format!("invalid framerate: {err}"),
		})
	}
}

/// How the encoder trades latency for compression at a given bitrate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqVideoPreset {
	/// Minimize encode time and buffering.
	LowLatency,
	/// Spend more effort per frame for better compression.
	Balanced,
	/// Spend the most effort the backend allows without queueing frames.
	Quality,
	/// A reported preset this binding cannot name. Rejected as input.
	Unknown,
}

impl TryFrom<MoqVideoPreset> for moq_video::encode::Preset {
	type Error = MoqError;

	fn try_from(preset: MoqVideoPreset) -> Result<Self, MoqError> {
		Ok(match preset {
			MoqVideoPreset::LowLatency => Self::LowLatency,
			MoqVideoPreset::Balanced => Self::Balanced,
			MoqVideoPreset::Quality => Self::Quality,
			MoqVideoPreset::Unknown => {
				return Err(MoqError::UnsupportedConfig {
					reason: "unknown video encoder preset".into(),
				});
			}
		})
	}
}

/// Whether rate control can drop a frame to stay under the bitrate cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqVideoFrameDrops {
	/// Rate control may skip frames.
	Allowed,
	/// Rate control encodes every frame.
	Never,
	/// A policy this binding cannot name.
	Unknown,
}

/// The settings the backend actually applied when it opened.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqVideoApplied {
	/// The effective preset, or `None` if the backend could not confirm one.
	pub preset: Option<MoqVideoPreset>,
	/// Backend controls for display. Their wording can change.
	pub controls: String,
	/// Whether a cut can force a keyframe.
	pub cut: bool,
	/// Whether rate control can skip frames.
	pub frame_drops: MoqVideoFrameDrops,
}

impl From<moq_video::encode::Applied> for MoqVideoApplied {
	fn from(applied: moq_video::encode::Applied) -> Self {
		use moq_video::encode::{FrameDrops, Preset};
		Self {
			preset: applied.preset.map(|preset| match preset {
				Preset::LowLatency => MoqVideoPreset::LowLatency,
				Preset::Balanced => MoqVideoPreset::Balanced,
				Preset::Quality => MoqVideoPreset::Quality,
				_ => MoqVideoPreset::Unknown,
			}),
			controls: applied.controls,
			cut: applied.cut,
			frame_drops: match applied.frame_drops {
				FrameDrops::Allowed => MoqVideoFrameDrops::Allowed,
				FrameDrops::Never => MoqVideoFrameDrops::Never,
				_ => MoqVideoFrameDrops::Unknown,
			},
		}
	}
}

/// Matrix between RGB and Y'CbCr.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MoqVideoMatrix {
	/// BT.601.
	Bt601,
	/// BT.709.
	Bt709,
	/// BT.2020 non-constant luminance.
	Bt2020,
}

/// Numeric range of the Y'CbCr samples.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MoqVideoRange {
	/// Studio swing, luma 16 to 235.
	Limited,
	/// Full swing, luma 0 to 255.
	Full,
}

/// Chromaticities of the RGB primaries.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MoqVideoPrimaries {
	/// SMPTE 170M (525-line BT.601).
	Smpte170m,
	/// BT.470 System B/G (625-line BT.601).
	Bt470bg,
	/// BT.709 and sRGB.
	Bt709,
	/// BT.2020.
	Bt2020,
}

/// Transfer curve between linear light and RGB values.
#[derive(Clone, Copy, uniffi::Enum)]
pub enum MoqVideoTransfer {
	/// SDR curve shared by BT.601, BT.709 and BT.2020.
	Bt709,
	/// SMPTE ST 2084 perceptual quantizer.
	Pq,
	/// ARIB STD-B67 hybrid log-gamma.
	Hlg,
}

/// The color space to signal in the bitstream. I420 samples already use this
/// space. RGBA uses its primaries and transfer and is converted with its matrix and range.
#[derive(Clone, Copy, uniffi::Record)]
pub struct MoqVideoColor {
	/// RGB to Y'CbCr matrix.
	pub matrix: MoqVideoMatrix,
	/// Y'CbCr sample range.
	pub range: MoqVideoRange,
	/// RGB primaries.
	pub primaries: MoqVideoPrimaries,
	/// RGB transfer curve.
	pub transfer: MoqVideoTransfer,
}

impl From<MoqVideoColor> for moq_video::Color {
	fn from(color: MoqVideoColor) -> Self {
		use moq_video::color::{Matrix, Primaries, Range, Transfer};
		Self {
			matrix: match color.matrix {
				MoqVideoMatrix::Bt601 => Matrix::Bt601,
				MoqVideoMatrix::Bt709 => Matrix::Bt709,
				MoqVideoMatrix::Bt2020 => Matrix::Bt2020,
			},
			range: match color.range {
				MoqVideoRange::Limited => Range::Limited,
				MoqVideoRange::Full => Range::Full,
			},
			primaries: match color.primaries {
				MoqVideoPrimaries::Smpte170m => Primaries::Smpte170m,
				MoqVideoPrimaries::Bt470bg => Primaries::Bt470bg,
				MoqVideoPrimaries::Bt709 => Primaries::Bt709,
				MoqVideoPrimaries::Bt2020 => Primaries::Bt2020,
			},
			transfer: match color.transfer {
				MoqVideoTransfer::Bt709 => Transfer::Bt709,
				MoqVideoTransfer::Pq => Transfer::Pq,
				MoqVideoTransfer::Hlg => Transfer::Hlg,
			},
		}
	}
}

/// Raw frame layout the caller will pass to [`MoqVideoProducer::write`], plus
/// the resolution and rate the encoder is opened at. Every written frame must
/// match `width` x `height`; scale before writing if your source moves.
#[derive(uniffi::Record)]
pub struct MoqVideoEncoderInput {
	/// The raw pixel layout.
	pub format: Arc<MoqVideoPixelFormat>,
	/// Encoded width in pixels. Must be even (I420 chroma is subsampled 2x2).
	pub width: u32,
	/// Encoded height in pixels. Must be even.
	pub height: u32,
	/// Nominal frames per second, used for the codec time base, the default
	/// bitrate, and rounding the join to whole frames. Must be non-zero.
	pub framerate: MoqVideoFrameRate,
	/// `None` infers limited-range BT.601 up to 576 lines and BT.709 above.
	#[uniffi(default = None)]
	pub color: Option<MoqVideoColor>,
}

/// Codec-side configuration.
#[derive(uniffi::Record)]
pub struct MoqVideoEncoderOutput {
	/// The codec used to encode this rendition.
	pub codec: Arc<MoqVideoCodec>,
	/// Target bitrate in bits per second. `None` derives one from the resolution
	/// and framerate.
	#[uniffi(default = None)]
	pub bitrate: Option<u64>,
	/// The time between join points: a keyframe opens a group this often,
	/// rounded to whole frames. `None` keyframes every two seconds; zero is
	/// refused.
	#[uniffi(default = None)]
	pub join: Option<std::time::Duration>,
	/// Which encoder to use. `None` prefers a platform hardware encoder, falling
	/// back to software with a logged warning that names why each hardware one was
	/// skipped.
	#[uniffi(default = None)]
	pub backend: Option<MoqVideoBackend>,
	/// Requested compression policy. `None` uses the encoder default (low latency).
	#[uniffi(default = None)]
	pub preset: Option<MoqVideoPreset>,
}

/// Input, codec settings, and publication ownership for a video producer.
#[derive(uniffi::Record)]
pub struct MoqVideoProducerOptions {
	/// The raw pictures the caller writes.
	pub input: MoqVideoEncoderInput,
	/// The codec settings used to encode those pictures.
	pub output: MoqVideoEncoderOutput,
	/// Published track name; `None` derives one from the codec.
	#[uniffi(default = None)]
	pub track: Option<String>,
	/// Session bandwidth allocator; absent keeps the configured bitrate.
	#[uniffi(default = None)]
	pub bandwidth: Option<Arc<MoqAllocator>>,
	/// The next lower rendition of the same source, when this one is encoded beside it.
	///
	/// Makes this rendition a simulcast rung: when the bandwidth grant can no longer fund
	/// it, it stops encoding and advertises itself disabled, so the lower renditions keep
	/// their share, and it resumes once the grant recovers. It takes the track priority
	/// one below the lower rendition's, so the allocator fills the lower one first. Needs
	/// [`bandwidth`](Self::bandwidth), and a ceiling above the lower rendition's. While nobody
	/// watches it, it closes its encoder but still follows the grant, so the catalog keeps
	/// saying whether the connection could fund it.
	#[uniffi(default = None)]
	pub lower: Option<Arc<MoqVideoProducer>>,
}

/// One raw video frame: pixels plus a presentation timestamp.
///
/// The pixel format and resolution are fixed by [`MoqVideoEncoderInput`] at
/// publish time, so a frame carries neither. `data` is exactly one picture in
/// that layout.
#[derive(uniffi::Record)]
pub struct MoqVideoFrame {
	/// Presentation timestamp.
	pub timestamp: MoqTimestamp,
	/// The pixels, in the configured layout.
	pub data: Vec<u8>,
}

/// One access unit emitted by a codec-only video encoder.
#[derive(uniffi::Record)]
pub struct MoqVideoPacket {
	/// Presentation timestamp.
	pub timestamp: MoqTimestamp,
	/// Encoded access-unit payload.
	pub data: Vec<u8>,
	/// Whether the access unit starts from a keyframe.
	pub keyframe: bool,
}

impl From<moq_video::encode::Encoded> for MoqVideoPacket {
	fn from(packet: moq_video::encode::Encoded) -> Self {
		Self {
			timestamp: packet.timestamp.into(),
			data: packet.payload.to_vec(),
			keyframe: packet.keyframe,
		}
	}
}

fn video_encoder_config(
	input: &MoqVideoEncoderInput,
	output: &MoqVideoEncoderOutput,
) -> Result<moq_video::encode::Config, MoqError> {
	let framerate = input.framerate.try_into()?;
	let mut config = moq_video::encode::Config::new(input.width, input.height, framerate);
	config.codec = output.codec.inner;
	config.color = input.color.map(Into::into);
	if let Some(preset) = output.preset {
		config.preset = preset.try_into()?;
	}
	config.backend = output.backend.clone().map(Into::into).unwrap_or_default();
	config.bitrate = output.bitrate.map(moq_net::bandwidth::Rate::from_bps);
	if let Some(join) = output.join {
		config.join = join;
	}
	Ok(config)
}

/// A codec-only video encoder, independent of any broadcast.
///
/// Submit pictures with [`encode`](Self::encode) and pop access units with
/// [`receive`](Self::receive) until it returns none. At the end of input,
/// [`flush`](Self::flush) and receive the rest before releasing it.
///
/// One call at a time: a call made while another is in flight fails with
/// [`MoqError::Busy`], so an unawaited caller can never queue raw pictures without bound.
/// Await each call before the next, and drop the pictures your source produces meanwhile.
#[derive(uniffi::Object)]
pub struct MoqVideoEncoder {
	/// Shared with the call holding the sink, which runs on the runtime and hands it back
	/// however its caller left.
	inner: Arc<std::sync::Mutex<SinkPhase>>,
	layout: Layout,
}

/// Where a [`MoqVideoEncoder`]'s sink stands.
enum SinkPhase {
	/// Ready for the next call.
	Idle(moq_video::encode::Sink),
	/// A call holds the sink.
	Busy,
	/// Closed, or released by a panic mid-call, so later calls fail. A call still holding the
	/// sink releases it when it finishes.
	Closed,
}

impl MoqVideoEncoder {
	/// Take the sink for one call: `Busy` while another call holds it, `Closed` once it
	/// closed or a panic released it.
	fn lease(&self) -> Result<SinkLease, MoqError> {
		let mut phase = self.inner.lock().checked()?;
		match std::mem::replace(&mut *phase, SinkPhase::Busy) {
			SinkPhase::Idle(sink) => Ok(SinkLease {
				slot: self.inner.clone(),
				sink: Some(sink),
			}),
			SinkPhase::Busy => Err(MoqError::Busy),
			SinkPhase::Closed => {
				*phase = SinkPhase::Closed;
				Err(MoqError::Closed)
			}
		}
	}
}

/// The sink, held by the one call running on a [`MoqVideoEncoder`] and handed back when that
/// call finishes, even when its caller stopped waiting (see [`codec`]).
struct SinkLease {
	slot: Arc<std::sync::Mutex<SinkPhase>>,
	sink: Option<moq_video::encode::Sink>,
}

impl std::ops::Deref for SinkLease {
	type Target = moq_video::encode::Sink;

	fn deref(&self) -> &Self::Target {
		self.sink.as_ref().expect("held until dropped")
	}
}

impl std::ops::DerefMut for SinkLease {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.sink.as_mut().expect("held until dropped")
	}
}

impl Drop for SinkLease {
	fn drop(&mut self) {
		let Some(sink) = self.sink.take() else { return };
		let mut phase = self.slot.lock().recover();
		if matches!(*phase, SinkPhase::Busy) && !std::thread::panicking() {
			*phase = SinkPhase::Idle(sink);
		} else {
			*phase = SinkPhase::Closed;
			// Outside the lock: releasing the sink joins its codec thread.
			drop(phase);
			drop(sink);
		}
	}
}

#[uniffi::export]
impl MoqVideoEncoder {
	/// Open a codec-only encoder from input and output settings.
	///
	/// Named `open` rather than `new`, since UniFFI's Kotlin and Python bindings have no async
	/// primary constructor.
	#[uniffi::constructor]
	pub async fn open(input: MoqVideoEncoderInput, output: MoqVideoEncoderOutput) -> Result<Arc<Self>, MoqError> {
		let config = video_encoder_config(&input, &output)?;
		let layout = Layout::new(&input, &config);
		let encoder = opening(async move { moq_video::encode::Sink::open(&config).await }).await?;
		Ok(Arc::new(Self {
			inner: Arc::new(std::sync::Mutex::new(SinkPhase::Idle(encoder))),
			layout,
		}))
	}

	/// The open encoder's backend name, such as `openh264`.
	pub fn name(&self) -> Result<String, MoqError> {
		Ok(self.lease()?.name().to_owned())
	}

	/// The controls the open encoder applied, which can differ from the request.
	pub fn applied(&self) -> Result<MoqVideoApplied, MoqError> {
		Ok(self.lease()?.applied().into())
	}

	/// Submit one raw picture, whose access units `receive` returns.
	pub async fn encode(&self, frame: MoqVideoFrame) -> Result<(), MoqError> {
		// Lease before converting, so a frame that arrives while busy is dropped unconverted.
		let mut sink = self.lease()?;
		let timestamp = frame.timestamp.try_into()?;
		let layout = self.layout;
		codec(async move {
			let surface = layout.surface(frame.data).await?;
			let frame = moq_video::Frame::new(timestamp, surface);
			Ok::<_, MoqError>(sink.encode(frame).await?)
		})
		.await
	}

	/// Pop the oldest ready access unit, or none while the codec holds the rest; call until none.
	pub fn receive(&self) -> Result<Option<MoqVideoPacket>, MoqError> {
		let mut sink = self.lease()?;
		Ok(sink.receive()?.map(MoqVideoPacket::from))
	}

	/// Force the next encoded picture to start a new group.
	pub async fn cut(&self) -> Result<(), MoqError> {
		let mut sink = self.lease()?;
		codec(async move { sink.cut().await }).await
	}

	/// Retune the live encoder in bits per second.
	pub async fn set_bitrate(&self, bitrate: u64) -> Result<(), MoqError> {
		let mut sink = self.lease()?;
		codec(async move { sink.set_bitrate(moq_net::bandwidth::Rate::from_bps(bitrate)).await }).await
	}

	/// Mark the end of input, so `receive` returns every access unit the codec still
	/// holds. The encoder stays open: the next picture starts new input.
	pub async fn flush(&self) -> Result<(), MoqError> {
		let mut sink = self.lease()?;
		codec(async move { sink.flush().await }).await
	}

	/// Release the codec, dropping any access unit not yet received, as dropping the handle does
	/// but without waiting for a garbage collector. A call in flight finishes, then releases it.
	/// Later calls fail with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		let mut phase = self.inner.lock().recover();
		let released = std::mem::replace(&mut *phase, SinkPhase::Closed);
		// Outside the lock: releasing the sink joins its codec thread.
		drop(phase);
		drop(released);
	}
}

/// Run a codec call on the runtime's workers rather than in its caller's poll.
///
/// The codec thread wakes the call, and UniFFI resumes the caller on the waking thread (Kotlin's
/// `Dispatchers.Unconfined` runs it there), where dropping a sink would join the codec thread
/// from itself. Spawned, a foreign cancel abandons only the wait: the codec call finishes and
/// hands its encoder back, so a call made meanwhile gets `Busy` and the encoder stays usable.
async fn codec<T, E>(call: impl Future<Output = Result<T, E>> + Send + 'static) -> Result<T, MoqError>
where
	T: Send + 'static,
	E: Into<MoqError> + Send + 'static,
{
	let (_, result) = spawn_codec(call);
	codec_result(result).await
}

/// Open an encoder on the runtime's workers, as [`codec`] runs its calls, but stop it once its
/// caller stops waiting: an open nobody takes would otherwise publish a rendition, or accept a
/// subscriber's request, only to drop it. Stopped on a worker, so its sink never joins the codec
/// thread from itself either.
async fn opening<T, E>(open: impl Future<Output = Result<T, E>> + Send + 'static) -> Result<T, MoqError>
where
	T: Send + 'static,
	E: Into<MoqError> + Send + 'static,
{
	struct Stop(tokio::task::AbortHandle);

	impl Drop for Stop {
		fn drop(&mut self) {
			// A no-op once the open finished.
			self.0.abort();
		}
	}

	let (task, result) = spawn_codec(open);
	let stop = Stop(task);
	let opened = codec_result(result).await;
	drop(stop);
	opened
}

/// Spawn a codec call on the runtime, delivering its result from the blocking pool.
///
/// A worker must never run host code: UniFFI resumes the caller on the waking thread, and a
/// continuation run there (Kotlin's `Dispatchers.Unconfined`) may block on work a worker owes,
/// such as a server close. So the result, or its loss to a panic or abort, wakes the caller from
/// a blocking-pool thread instead.
fn spawn_codec<T: Send + 'static>(
	call: impl Future<Output = T> + Send + 'static,
) -> (tokio::task::AbortHandle, tokio::sync::oneshot::Receiver<T>) {
	/// Hands the result, or its absence on drop, to the blocking pool to deliver.
	struct Deliver<T: Send + 'static>(Option<tokio::sync::oneshot::Sender<T>>);

	impl<T: Send + 'static> Deliver<T> {
		fn send(mut self, value: T) {
			let sender = self.0.take().expect("sent once");
			// A runtime shutting down drops the closure unrun, which still ends the wait.
			drop(crate::ffi::runtime().spawn_blocking(move || drop(sender.send(value))));
		}
	}

	impl<T: Send + 'static> Drop for Deliver<T> {
		fn drop(&mut self) {
			if let Some(sender) = self.0.take() {
				drop(crate::ffi::runtime().spawn_blocking(move || drop(sender)));
			}
		}
	}

	let (sender, receiver) = tokio::sync::oneshot::channel();
	let deliver = Deliver(Some(sender));
	let task = crate::ffi::runtime().spawn(async move {
		let deliver = deliver;
		let value = call.await;
		deliver.send(value);
	});
	(task.abort_handle(), receiver)
}

async fn codec_result<T: Send, E>(result: tokio::sync::oneshot::Receiver<Result<T, E>>) -> Result<T, MoqError>
where
	E: Into<MoqError> + Send,
{
	crate::ffi::run(async move { result.await.map_err(|_| panic_error())?.map_err(Into::into) }).await
}

/// Producer for a raw-video track.
///
/// Constructed from a broadcast's media catalog. Each [`write`](Self::write) accepts a
/// [`MoqVideoFrame`] whose `data` is in the pixel format declared by the [`MoqVideoEncoderInput`]
/// passed at publish time.
///
/// One call at a time: a call made while another is in flight fails with
/// [`MoqError::Busy`], so an unawaited camera callback can never queue raw frames without
/// bound. Await each [`write`](Self::write) before the next, and drop the frames your source
/// produces meanwhile.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped`, unless this producer served a track request and a request handler is live:
/// then the broadcast's next request for the track serves it, once per join so a handler failing
/// every time cannot loop. Still open when its broadcast closes, it is released then, and a reader
/// still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqVideoProducer {
	/// Shared with the call holding the producer, which runs on the runtime (see [`codec`]), and
	/// registered with the broadcast, so its close reaches a call this handle no longer waits on.
	phase: Arc<VideoState>,
	layout: Layout,
	/// The allocator the producer reserves against, `None` when published without one. Held
	/// so the reservation's registry outlives extra bandwidth handles.
	bandwidth: Option<Arc<MoqAllocator>>,
}

/// A video producer's phase under its one lock, and the signal a close stops a call with.
struct VideoState {
	phase: std::sync::Mutex<VideoPhase>,
	/// Closed by the handle's close or its broadcast's. A call in flight holds the producer, and with it the track,
	/// so the close can't release it directly: it stops the call, whose lease then drops it.
	stop: kio::Producer<()>,
	/// Here rather than on the handle, so a call that outlives it keeps the broadcast live until it
	/// releases the producer.
	hold: crate::producer::Hold,
}

impl VideoState {
	fn new(producer: moq_video::encode::Producer, owner: &Arc<crate::producer::Owner>) -> Self {
		Self {
			phase: std::sync::Mutex::new(VideoPhase::Idle(Box::new(producer))),
			stop: kio::Producer::new(()),
			hold: crate::producer::Hold::new(owner),
		}
	}
}

impl std::ops::Deref for VideoState {
	type Target = std::sync::Mutex<VideoPhase>;

	fn deref(&self) -> &Self::Target {
		&self.phase
	}
}

/// Where a video producer stands.
///
/// The encoder lives in a [`Sink`](moq_video::encode::Sink) inside the producer, which owns
/// the thread it runs on: uniffi hands this object to whichever thread the caller writes
/// from, and an encoder built on one thread and dropped on another unbalances the
/// per-thread COM apartment the Windows backend opens.
enum VideoPhase {
	/// Ready for the next call. Boxed, since it dwarfs the other phases.
	Idle(Box<moq_video::encode::Producer>),
	/// A call holds the producer; what the handle reads meanwhile was read when it took it.
	/// Once [`VideoState::stop`] closed, the call is releasing the producer and the handle is
	/// closed.
	Busy {
		/// For [`MoqVideoProducer::demand`].
		demand: moq_net::track::Demand,
		/// For a rendition above this one to open on.
		rung: moq_video::encode::Rung,
		/// For [`MoqVideoProducer::reservation`]; weak, so a finish releases the claim before
		/// its drain as it would without a handle reading it.
		reservation: std::sync::Weak<moq_net::bandwidth::Reservation>,
	},
	/// Finished, closed, released with its broadcast, or released by a panic.
	Closed,
}

impl MoqVideoProducer {
	/// Take the producer for one call: `Busy` while another call holds it, `Closed` once it
	/// finished or its broadcast closed.
	fn lease(&self) -> Result<ProducerLease, MoqError> {
		let mut phase = self.phase.lock().checked()?;
		if self.stopped() {
			return Err(MoqError::Closed);
		}
		match std::mem::replace(&mut *phase, VideoPhase::Closed) {
			VideoPhase::Idle(producer) => {
				*phase = VideoPhase::Busy {
					demand: producer.demand(),
					rung: producer.rung(),
					reservation: Arc::downgrade(producer.reservation()),
				};
				Ok(ProducerLease {
					phase: self.phase.clone(),
					producer: Some(producer),
				})
			}
			busy @ VideoPhase::Busy { .. } => {
				*phase = busy;
				Err(MoqError::Busy)
			}
			VideoPhase::Closed => Err(MoqError::Closed),
		}
	}

	/// Whether a broadcast close is releasing the producer a call holds.
	fn stopped(&self) -> bool {
		self.phase.stop.is_closed()
	}

	/// This rendition's place in a simulcast ladder, read through a call in flight.
	fn rung(&self) -> Result<moq_video::encode::Rung, MoqError> {
		match &*self.phase.lock().checked()? {
			VideoPhase::Idle(producer) => Ok(producer.rung()),
			VideoPhase::Busy { rung, .. } if !self.stopped() => Ok(rung.clone()),
			VideoPhase::Busy { .. } | VideoPhase::Closed => Err(MoqError::Closed),
		}
	}

	/// The bitrate the encoder produces at, or 0 while disabled.
	#[cfg(test)]
	pub(crate) fn applied_bitrate(&self) -> u64 {
		match &*self.phase.lock().recover() {
			VideoPhase::Idle(producer) => producer.bitrate().map_or(0, moq_net::bandwidth::Rate::as_bps),
			_ => panic!("read between calls"),
		}
	}
}

/// The producer, held by the one call running on a [`MoqVideoProducer`] and handed back when that
/// call finishes, even when its caller stopped waiting (see [`codec`]). A finish consumes it,
/// closing the handle.
struct ProducerLease {
	phase: Arc<VideoState>,
	/// `None` once a finish took it.
	producer: Option<Box<moq_video::encode::Producer>>,
}

impl ProducerLease {
	fn producer(&mut self) -> &mut moq_video::encode::Producer {
		self.producer.as_mut().expect("held until taken")
	}

	/// Consume the producer, closing the handle once this lease drops.
	fn take(&mut self) -> moq_video::encode::Producer {
		*self.producer.take().expect("held until taken")
	}

	/// Run the call `f` builds as [`codec`] does, unless the broadcast closes first. The close
	/// drops the call, and this lease and any producer it took with it, so the track ends without
	/// waiting on the codec. The worker dropping it may still wait out the frame the codec
	/// thread is encoding.
	async fn call<T, E, F>(self, f: impl FnOnce(Self) -> F) -> Result<T, MoqError>
	where
		T: Send + 'static,
		E: Into<MoqError> + Send + 'static,
		F: Future<Output = Result<T, E>> + Send + 'static,
	{
		let stop = self.phase.stop.consume();
		let call = f(self);
		codec(async move {
			tokio::select! {
				biased;
				() = kio::wait(|waiter| stop.poll_closed(waiter)) => Err(MoqError::Closed),
				result = call => result.map_err(Into::into),
			}
		})
		.await
	}
}

impl Drop for ProducerLease {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		let mut phase = self.phase.lock().recover();
		let released = std::mem::replace(&mut *phase, VideoPhase::Closed);
		let Some(producer) = self.producer.take() else {
			drop(phase);
			drop(released);
			self.phase.hold.release();
			return;
		};
		// The broadcast closed during the call, or a panic left the producer mid-call: release
		// it rather than reuse it. Outside the lock, since releasing the track wakes its readers.
		if self.phase.stop.is_closed() || std::thread::panicking() {
			drop(phase);
			drop(released);
			drop(producer);
		} else {
			*phase = VideoPhase::Idle(producer);
		}
	}
}

// Closed with its broadcast before its finish, the track is released as a drop would.
impl crate::producer::Child for VideoState {
	fn close(&self) {
		let _guard = crate::ffi::runtime().enter();
		let mut phase = self.lock().recover();
		// Under the lock a lease is handed back under, so a call either sees the stop when it
		// hands the producer back, or already did and left it here to release.
		let _ = self.stop.close();
		let released = match std::mem::replace(&mut *phase, VideoPhase::Closed) {
			VideoPhase::Idle(producer) => Some(producer),
			// The call in flight sees the stop and releases the producer it holds.
			busy @ VideoPhase::Busy { .. } => {
				*phase = busy;
				None
			}
			VideoPhase::Closed => None,
		};
		// Outside the lock: releasing the track wakes its readers, and a host may resume one
		// inline that calls back into this handle.
		drop(phase);
		drop(released);
		self.hold.release();
	}
}

impl Drop for MoqVideoProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::runtime().enter();
		let mut phase = self.phase.lock().recover();
		// A call still in flight keeps the producer, still reachable by a broadcast close, and
		// releases it on a runtime worker once it hands it back to a phase only it holds.
		if matches!(*phase, VideoPhase::Busy { .. }) {
			return;
		}
		let released = std::mem::replace(&mut *phase, VideoPhase::Closed);
		// Outside the lock: releasing the track wakes its readers, and a host may resume one
		// inline that calls back into this producer or closes its broadcast.
		drop(phase);
		drop(released);
	}
}

#[uniffi::export]
impl MoqVideoProducer {
	/// The current encoder's backend name, or `None` while unwatched or disabled
	/// writes have left the encoder closed. A write can reopen it.
	pub fn name(&self) -> Result<Option<String>, MoqError> {
		Ok(self.lease()?.producer().name().map(str::to_owned))
	}

	/// The current encoder's effective settings, or `None` while no encoder is open.
	pub fn applied(&self) -> Result<Option<MoqVideoApplied>, MoqError> {
		Ok(self.lease()?.producer().applied().map(Into::into))
	}

	/// A watch-only handle to whether this video track has subscribers.
	/// Wait for demand before writing a finite clip, since unwatched writes are dropped.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		let demand = match &*self.phase.lock().checked()? {
			VideoPhase::Idle(producer) => producer.demand(),
			VideoPhase::Busy { demand, .. } if !self.stopped() => demand.clone(),
			VideoPhase::Busy { .. } | VideoPhase::Closed => return Err(MoqError::Closed),
		};
		Ok(MoqTrackDemand::new(demand))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. A call in flight fails with `Closed` and releases the encoder, as
	/// every later call does; closing again is a no-op.
	pub fn close(&self) {
		crate::producer::Child::close(&*self.phase);
	}

	/// Encode and publish one raw frame.
	///
	/// A backend that pipelines publishes an earlier frame's output here, so a
	/// call that emits nothing on the wire is normal rather than an error. While a
	/// [`lower`](MoqVideoProducerOptions::lower) rung is disabled for lack of
	/// bandwidth, the frame is dropped without encoding. Unwatched writes drop the frame and
	/// close the encoder, leaving the rendition advertised, until the next viewer reopens it
	/// on a keyframe.
	///
	/// Published against a [`MoqAllocator`], the encoder follows the bandwidth grant here,
	/// before encoding, so it retunes between frames rather than mid-encode.
	///
	/// Fails with `Busy` while another call is in flight, so a source that outruns the
	/// encoder drops the frame instead of queueing it.
	pub async fn write(&self, frame: MoqVideoFrame) -> Result<(), MoqError> {
		// A buffer that isn't one picture at the configured size is rejected here,
		// by the surface constructors, rather than reinterpreted.
		// Lease before converting, so a frame that arrives while busy is dropped unconverted.
		let lease = self.lease()?;
		let timestamp = frame.timestamp.try_into()?;
		let layout = self.layout;
		lease
			.call(|mut lease| async move {
				let surface = layout.surface(frame.data).await?;
				let frame = moq_video::Frame::new(timestamp, surface);
				lease.producer().write(frame).await.map_err(MoqError::writing_video)
			})
			.await
	}

	/// Cut a new group at the next written frame.
	///
	/// Optional. The encoder already keyframes every
	/// [`join`](MoqVideoEncoderOutput::join), and each of those cuts a
	/// group, so a subscriber can always join without you calling this. Reach for
	/// it only to place the boundaries yourself: aligning groups with something
	/// the encoder cannot see, such as a scene change, a source switch, or
	/// resuming after an idle gap.
	///
	/// The next frame is encoded as a keyframe, which closes the open group and
	/// starts a new one at it. Calling this repeatedly before that frame arrives
	/// cuts once, not several times.
	///
	/// Fails when the selected encoder cannot force a keyframe (a V4L2 driver
	/// without the control): nothing is queued, and groups keep falling at the
	/// configured interval.
	pub async fn cut(&self) -> Result<(), MoqError> {
		self.lease()?
			.call(|mut lease| async move { lease.producer().cut().await })
			.await
	}

	/// Retune the live encoder to `bitrate` bits per second, taking effect from
	/// roughly the next frame. No keyframe is forced, so this is cheap enough to
	/// drive from a congestion controller.
	///
	/// The configured bitrate is a ceiling on some backends (openh264 rejects a
	/// raise above the rate it opened at), so set
	/// [`bitrate`](MoqVideoEncoderOutput::bitrate) to the highest you will ask for
	/// and adapt downwards from there.
	///
	/// When this producer was published against a [`MoqAllocator`], the reservation
	/// and the grant's ceiling move with it, so a later grant cannot retune above this
	/// value.
	///
	/// Errors if the backend refuses the rate: some cannot retune while running, and
	/// openh264 cannot raise past its opening rate. That is not fatal: the encoder
	/// keeps running at its current rate, so stop adapting rather than stop
	/// publishing. An error saying the codec session ended means the encoder stopped.
	/// `Busy` is not a refusal: a write is in flight, so try again on the next tick.
	pub async fn set_bitrate(&self, bitrate: u64) -> Result<(), MoqError> {
		self.lease()?
			.call(|mut lease| async move {
				lease
					.producer()
					.set_bitrate(moq_net::bandwidth::Rate::from_bps(bitrate))
					.await
			})
			.await
	}

	/// This encoder's bandwidth reservation, if it was published against a
	/// [`MoqAllocator`]. The producer owns the claim, not the handle: dropping the
	/// handle keeps it, and [`finish`](Self::finish) releases it however many handles
	/// remain, after which they read no rate. A frame that changes the decoder
	/// identity publishes under a new track name and reserves against that track
	/// instead, releasing the old claim, so read this again after [`write`](Self::write).
	pub fn reservation(&self) -> Option<Arc<MoqReservation>> {
		self.bandwidth.as_ref()?;
		let phase = self.phase.lock().recover();
		let reservation = match &*phase {
			VideoPhase::Idle(producer) => producer.reservation().clone(),
			VideoPhase::Busy { reservation, .. } if !self.stopped() => reservation.upgrade()?,
			VideoPhase::Busy { .. } | VideoPhase::Closed => return None,
		};
		Some(Arc::new(MoqReservation::borrowed(&reservation)))
	}

	/// Flush any frames the codec is still holding and finalize the track.
	///
	/// With a known end the catalog serves the track until history eviction (max age or 64 tracks).
	/// Otherwise the broadcast keeps it until close.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	///
	/// `end` is where the video stops, exclusive: later than the timestamp of every frame written,
	/// or the finish fails with `Invalid` and drops the track unfinished. An encoder states no
	/// frame durations, so without it the end is unknown; none is guessed from the framerate. An
	/// `end` without a scale fails too, but leaves the track open. A track that published nothing,
	/// such as one nobody watched, leaves the catalog at once and frees its name when given an
	/// `end`.
	#[uniffi::method(default(end = None))]
	pub async fn finish(&self, end: Option<MoqTimestamp>) -> Result<(), MoqError> {
		let lease = self.lease()?;
		// Refused with the producer still leased, which hands it back.
		let end = end.map(MoqTimestamp::end).transpose()?;
		let result = lease
			.call(|mut lease| async move {
				// A failed drain already ended the track, so readers see the failure rather than a
				// truncated stream that looks complete.
				let finished = lease.take().finish(end).await.map_err(MoqError::writing_video)?;
				// `Closed` once a close stopped this call, which then releases the track.
				let owner = lease.phase.hold.owner()?;
				if let Some(hold) = finished {
					owner.keep(hold);
				}
				Ok::<_, MoqError>(())
			})
			.await;
		self.phase.hold.release();
		result
	}
}

#[uniffi::export]
impl MoqVideoProducer {
	/// Open a video track on the catalog's broadcast, encoding the raw frames written to
	/// it.
	///
	/// The encoder opens here, so an unsupported codec, resolution, or backend
	/// fails now rather than on the first frame. [`MoqVideoProducerOptions::track`]
	/// chooses the track name; `None` derives one from the codec. The catalog
	/// rendition is published immediately so a subscriber can discover the track
	/// before a frame is written to it.
	///
	/// Set `options.bandwidth` to reserve this track's configured bitrate against the
	/// session's allocator and follow the grant between frames with the same policy the
	/// Rust capture encoder uses. [`set_bitrate`](MoqVideoProducer::set_bitrate) is
	/// the manual ceiling: it retunes the encoder and moves the reservation. Set
	/// `options.lower` too for each rendition above the lowest of one source.
	///
	/// Named `open` rather than `new`, since UniFFI's Kotlin and Python bindings have no async
	/// primary constructor.
	#[uniffi::constructor]
	pub async fn open(
		catalog: &crate::media::MoqMediaCatalogProducer,
		options: MoqVideoProducerOptions,
	) -> Result<Arc<MoqVideoProducer>, MoqError> {
		Self::start(catalog, None, options).await
	}

	/// Open a video track on the track a subscriber's `request` asks for, as [`open`](Self::open)
	/// does on a track of its own.
	///
	/// This is how an on-demand publisher serves a track asked for again after its producer was
	/// released while read: serve it with the options it was first published with. Options that
	/// change the track info its readers hold end the track with `MalformedTrack` and fail here;
	/// nothing checks the codec settings, which its readers decode with, so keep those too. The
	/// request names the track, so [`MoqVideoProducerOptions::track`] must be `None`, and it
	/// must belong to the catalog's broadcast. A config this machine can't encode rejects the
	/// request with `NotFound`.
	#[uniffi::constructor]
	pub async fn requested(
		catalog: &crate::media::MoqMediaCatalogProducer,
		request: Arc<crate::producer::MoqTrackRequest>,
		options: MoqVideoProducerOptions,
	) -> Result<Arc<MoqVideoProducer>, MoqError> {
		Self::start(catalog, Some(request), options).await
	}
}

impl MoqVideoProducer {
	async fn start(
		catalog: &crate::media::MoqMediaCatalogProducer,
		request: Option<Arc<crate::producer::MoqTrackRequest>>,
		options: MoqVideoProducerOptions,
	) -> Result<Arc<MoqVideoProducer>, MoqError> {
		let owner = catalog.owner();

		let MoqVideoProducerOptions {
			input,
			output,
			track,
			bandwidth,
			lower,
		} = options;
		let config = video_encoder_config(&input, &output)?;
		let layout = Layout::new(&input, &config);
		let mut options = moq_video::encode::Options::new(config);
		options.track = track;
		if let Some(bandwidth) = &bandwidth {
			options.bandwidth = bandwidth.inner().clone();
		}
		if let Some(lower) = lower {
			if bandwidth.is_none() {
				return Err(MoqError::Video {
					reason: "a lower rendition needs a bandwidth allocator to follow".into(),
				});
			}
			options.lower = Some(lower.rung()?);
		}

		// Out of the broadcast's lock, which the probe and the encoder open would hold for as
		// long as the codec takes to start.
		let (target, catalog) = owner.with_state(|state| Ok((state.broadcast.clone(), state.catalog.clone())))?;
		let producer = match request {
			None => {
				opening(async move {
					let producer = moq_video::encode::Producer::new(&target, catalog, options).await;
					producer.map_err(MoqError::publishing)
				})
				.await?
			}
			Some(request) => {
				let (request, answering) = request.take_in(owner)?;
				answering.settle(opening(moq_video::encode::Producer::requested(request, catalog, options)).await)?
			}
		};
		let _guard = crate::ffi::enter();
		let phase = owner.adopt(Arc::new(VideoState::new(producer, owner)))?;
		Ok(Arc::new(MoqVideoProducer {
			phase,
			layout,
			bandwidth,
		}))
	}
}

/// How a subscriber wants video decoded and delivered.
#[derive(Clone, uniffi::Record)]
pub struct MoqVideoDecoderOutput {
	/// Ask the decoder to emit frames at this size instead of the stream's
	/// native one. Best effort: only NVDEC has a built-in scaler and honors it for
	/// free; VideoToolbox, Media Foundation, MediaCodec, VAAPI, V4L2, and kodecs-h264
	/// ignore it and decode at the stream's native size. Read each frame's own
	/// dimensions rather than assuming this took. Both dimensions must be even.
	#[uniffi(default = None)]
	pub resize: Option<crate::media::MoqDimensions>,
	/// How far behind the live edge to play: where a cold join starts and when a
	/// stalled group is skipped. Same knob as
	/// [`MoqAudioDecoderOutput::delay`](crate::audio::MoqAudioDecoderOutput::delay).
	/// `None` leaves `min` unset and sets `max` to zero.
	#[uniffi(default = None)]
	pub delay: Option<crate::consumer::MoqDelay>,
	/// Measure the playout delay from arrival timing, never below `delay.min`.
	/// `false` holds exactly `delay.min`.
	#[uniffi(default = true)]
	pub estimate: bool,
	/// Keep each frame in the surface its decoder produced, for
	/// [`MoqVideoDecodedFrame::surface`]. `false`, the default, downloads every
	/// frame to CPU memory as it is decoded, so
	/// [`MoqVideoDecodedFrame::pixels`] never meets a surface it cannot read.
	///
	/// Only a platform with a [`MoqVideoSurface`] variant accepts it (macOS and iOS
	/// today). On those platforms, surface output uses VideoToolbox. Automatic and
	/// hardware selection pick it, and software or any other named backend fails with
	/// [`MoqError::Unsupported`].
	#[uniffi(default = false)]
	pub surface: bool,
	/// `None` selects `Oldest`, reaching back by `delay.max`.
	/// To decode every cached group, pass a delay with both `min` and `max` unset.
	#[uniffi(default = None)]
	pub start: Option<crate::media::MoqDecodeStart>,
	/// Which decoder to use. `None` prefers a platform hardware decoder, falling
	/// back to software, and may pick the higher-latency V4L2 decoder on a
	/// Raspberry Pi 4. Choose software for lower-latency H.264 playback with kodecs-h264.
	#[uniffi(default = None)]
	pub backend: Option<MoqVideoBackend>,
}

impl Default for MoqVideoDecoderOutput {
	fn default() -> Self {
		Self {
			resize: None,
			delay: None,
			estimate: true,
			surface: false,
			start: None,
			backend: None,
		}
	}
}

/// A video rendition to subscribe to, and how to decode it, for [`MoqVideoConsumer::subscribe`].
#[derive(uniffi::Record)]
pub struct MoqVideoTrackConfig {
	/// The rendition ID in the catalog.
	pub id: String,
	/// The rendition configuration, from the catalog.
	pub rendition: crate::media::MoqVideo,
	/// How to decode and deliver it; absent takes the defaults.
	#[uniffi(default)]
	pub output: MoqVideoDecoderOutput,
}

/// A borrowed platform handle to a decoded frame's surface, from
/// [`MoqVideoDecodedFrame::surface`].
///
/// The handle is valid while the frame it came from is alive and no longer.
/// Keep the frame until every GPU command reading the surface has completed:
/// the surface belongs to the decoder's pool, and releasing the frame is what
/// lets the decoder reuse it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqVideoSurface {
	/// An Apple `CVPixelBufferRef` from VideoToolbox, IOSurface-backed NV12.
	PixelBuffer {
		/// The borrowed CVPixelBuffer address, valid while the frame is held.
		pointer: u64,
	},
	/// A platform surface this version of the bindings cannot name yet.
	Unknown,
}

/// One decoded video frame, owning the surface it was decoded into.
///
/// [`close`](Self::close), or dropping (or destroying) the frame, releases that
/// surface to the decoder's pool, so hold only the frames you are still using: a
/// consumer that keeps many stalls decoding once the pool runs dry. The frame
/// outlives its [`MoqVideoConsumer`], including after
/// [`cancel`](MoqVideoConsumer::cancel), and may be used and released from any thread.
#[derive(uniffi::Object)]
pub struct MoqVideoDecodedFrame {
	/// `None` once [`close`](Self::close) released it.
	frame: std::sync::Mutex<Option<moq_video::Frame>>,
	timestamp: moq_net::Timestamp,
	size: moq_video::Size,
}

impl MoqVideoDecodedFrame {
	fn new(frame: moq_video::Frame) -> Self {
		Self {
			timestamp: frame.timestamp,
			size: frame.size(),
			frame: std::sync::Mutex::new(Some(frame)),
		}
	}
}

#[uniffi::export]
impl MoqVideoDecodedFrame {
	/// Presentation timestamp.
	pub fn timestamp(&self) -> MoqTimestamp {
		self.timestamp.into()
	}

	/// Frame width in pixels: what the stream decoded to, since `resize` is only
	/// a hint.
	pub fn width(&self) -> u32 {
		self.size.width
	}

	/// Frame height in pixels.
	pub fn height(&self) -> u32 {
		self.size.height
	}

	/// Release the surface to the decoder's pool here, not when the handle is. Every
	/// [`surface`](Self::surface) handle is invalid afterward, and later
	/// [`pixels`](Self::pixels) and [`surface`](Self::surface) calls fail with
	/// [`MoqError::Closed`]. Closing again is a no-op.
	pub fn close(&self) {
		let frame = self.frame.lock().recover().take();
		drop(frame);
	}

	/// The pixels, converted to `format` on each call: I420 is Y, then U, then V
	/// (`width * height * 3 / 2` bytes); RGBA is `width * height * 4` bytes.
	/// Neither has row padding.
	///
	/// A retained surface is downloaded first.
	pub fn pixels(&self, format: Arc<MoqVideoPixelFormat>) -> Result<Vec<u8>, MoqError> {
		let frame = self.frame.lock().checked()?;
		let surface = &frame.as_ref().ok_or(MoqError::Closed)?.surface;
		match format.0 {
			PixelFormat::I420 => surface.to_i420().map(|i420| i420.into_owned().into_data()),
			PixelFormat::Rgba => surface
				.to_rgba(&moq_video::convert::Config::default())
				.map(|rgba| rgba.into_data()),
		}
		.map_err(|err| MoqError::Codec {
			reason: err.to_string(),
		})
	}

	/// A borrowed handle to the decoder's surface, or `None` when the frame is
	/// in CPU memory.
	///
	/// Only a [`surface`](MoqVideoDecoderOutput::surface) decode produces one.
	pub fn surface(&self) -> Result<Option<MoqVideoSurface>, MoqError> {
		let frame = self.frame.lock().checked()?;
		Ok(match &frame.as_ref().ok_or(MoqError::Closed)?.surface {
			moq_video::Surface::I420(_) => None,
			#[cfg(any(target_os = "macos", target_os = "ios"))]
			moq_video::Surface::PixelBuffer(pixels) => Some(MoqVideoSurface::PixelBuffer {
				pointer: pixels.buffer().addr().get() as u64,
			}),
			_ => Some(MoqVideoSurface::Unknown),
		})
	}
}

/// One item of a [`MoqVideoConsumer`] read, in delivery order: a decoded picture, or a
/// break between them.
///
/// Mirrors `moq_video::decode::Read`, the same shape as
/// [`MoqAudioRead`](crate::audio::MoqAudioRead), so a player handles loss and ends alike
/// for every media type.
#[derive(uniffi::Enum)]
pub enum MoqVideoRead {
	/// A decoded picture.
	Frame {
		/// The decoded frame, holding a decoder buffer until it is released.
		frame: Arc<MoqVideoDecodedFrame>,
	},
	/// Media after what was already read was lost: a group was skipped or never arrived.
	/// Every picture from before the loss precedes it, and what follows does not continue
	/// what came before.
	Gap {
		/// The furthest presentation point already read.
		timestamp: MoqTimestamp,
		/// An upper bound on how long until the next picture resumes.
		duration: std::time::Duration,
	},
	/// The publisher stopped its encoder: it paused, switched source, or finished.
	///
	/// The stopped encoder's last pictures precede it; what follows comes from a fresh
	/// encoder.
	End {
		/// Where the stopped encoder's media stops.
		end: MoqTimestamp,
	},
	/// A read kind this version of the bindings cannot name yet, carrying no media: read past it.
	Unknown,
}

impl MoqVideoRead {
	/// The binding's read for `read`.
	fn new(read: moq_video::decode::Read) -> Self {
		match read {
			moq_video::decode::Read::Frame(frame) => Self::Frame {
				frame: Arc::new(MoqVideoDecodedFrame::new(frame)),
			},
			moq_video::decode::Read::Gap {
				timestamp, duration, ..
			} => Self::Gap {
				timestamp: timestamp.into(),
				duration: crate::ffi::duration(duration),
			},
			moq_video::decode::Read::End { end, .. } => Self::End { end: end.into() },
			_ => Self::Unknown,
		}
	}
}

struct VideoConsumerInner {
	consumer: moq_video::decode::Consumer,
	delay: Arc<AtomicU64>,
}

impl VideoConsumerInner {
	async fn next(&mut self) -> Result<Option<MoqVideoRead>, MoqError> {
		let read = self.consumer.read().await;
		self.delay.store(nanos(self.consumer.delay()), Ordering::Relaxed);
		Ok(read?.map(MoqVideoRead::new))
	}
}

/// The nanoseconds [`MoqVideoConsumer::delay`] reads back, saturated for FFI durations.
fn nanos(duration: Duration) -> u64 {
	crate::ffi::duration(duration).as_nanos() as u64
}

/// Consumer for a video track decoded inside the bindings.
#[derive(uniffi::Object)]
pub struct MoqVideoConsumer {
	task: crate::ffi::Task<VideoConsumerInner>,
	/// Mirrors the decoder's delay after each read, so it stays readable while
	/// [`Self::next`] holds the decoder.
	delay: Arc<AtomicU64>,
}

#[uniffi::export]
impl MoqVideoConsumer {
	/// The next decoded frame, gap, or encoder end, or `None` once the track ends.
	pub async fn next(&self) -> Result<Option<MoqVideoRead>, MoqError> {
		self.task.run(|mut state| async move { state.next().await }).await
	}

	/// The playout delay to hold ahead of the playhead: the fixed
	/// [`MoqVideoDecoderOutput::delay`]'s min, or with
	/// [`MoqVideoDecoderOutput::estimate`] the estimate from every frame read
	/// so far.
	///
	/// The estimate measures when [`Self::next`] returns each frame, so call it
	/// again as soon as the previous frame is handled rather than pacing reads
	/// to the display.
	pub fn delay(&self) -> Duration {
		Duration::from_nanos(self.delay.load(Ordering::Relaxed))
	}

	/// Make current and future reads return `Cancelled`.
	///
	/// Terminal: the decoder session is released here, not when the handle is.
	/// Frames already returned stay valid until they are released.
	pub fn cancel(&self) {
		self.task.cancel();
	}
}

/// Rebuild the catalog rendition the decoder needs from what the FFI catalog handed out.
///
/// The inverse of the conversion in [`crate::media::convert_catalog`]. An unrecognized codec name
/// is rejected here; a recognized one the native backends can't open is rejected when the decoder
/// opens, which is still before the first frame.
fn video_config(catalog_video: crate::media::MoqVideo) -> Result<hang::catalog::VideoConfig, MoqError> {
	if !catalog_video.enabled {
		return Err(MoqError::NotFound);
	}
	let codec = catalog_video
		.codec
		.parse::<hang::catalog::VideoCodec>()
		.map_err(|err| MoqError::UnsupportedConfig {
			reason: format!("{err}"),
		})?;

	if matches!(codec, hang::catalog::VideoCodec::Unknown(_)) {
		return Err(MoqError::UnsupportedConfig {
			reason: format!("unknown video codec: {codec}"),
		});
	}

	let mut config = hang::catalog::VideoConfig::new(codec);
	config.start = catalog_video.start;
	config.end = catalog_video.end;
	config.timescale = catalog_video.timescale;
	config.label = catalog_video.label;
	config.track = catalog_video.track;
	config.description = catalog_video.description.map(Into::into);
	if let Some(coded) = catalog_video.coded {
		config.coded_width = Some(coded.width);
		config.coded_height = Some(coded.height);
	}
	if let Some(aspect) = catalog_video.display_aspect {
		config.display_aspect_width = Some(aspect.width);
		config.display_aspect_height = Some(aspect.height);
	}
	config.bitrate = catalog_video.bitrate;
	config.preference = catalog_video.preference;
	config.framerate = catalog_video.framerate;
	config.jitter = catalog_video.jitter;
	config.container = catalog_video.container.try_into()?;
	Ok(config)
}

/// Whether [`MoqVideoSurface`] has a variant on this platform, so a frame can retain its surface.
const HAS_SURFACE: bool = cfg!(any(target_os = "macos", target_os = "ios"));

/// Select the decoder output and ensure a surface request opens VideoToolbox only.
fn decoder_output(
	surface: bool,
	has_surface: bool,
	backend: moq_video::decode::Backend,
) -> Result<(moq_video::Output, moq_video::decode::Backend), MoqError> {
	use moq_video::{Output, decode::Backend};
	if !surface {
		return Ok((Output::Cpu, backend));
	}
	if !has_surface {
		return Err(MoqError::Unsupported);
	}
	let backend = match backend {
		Backend::Auto | Backend::Hardware => Backend::Named("videotoolbox".into()),
		Backend::Named(ref name) if name == "videotoolbox" => backend,
		_ => return Err(MoqError::Unsupported),
	};
	Ok((Output::Native, backend))
}

#[uniffi::export]
impl MoqVideoConsumer {
	/// Subscribe to a video rendition and decode it inside the bindings, as
	/// [`MoqMediaTrackConsumer::subscribe`](crate::media::MoqMediaTrackConsumer::subscribe) reads
	/// one encoded.
	///
	/// The rendition comes from the catalog (see
	/// [`MoqMediaCatalogConsumer::next`](crate::media::MoqMediaCatalogConsumer::next)); the codec
	/// is read from it. A codec or description this build cannot decode, or a stream every
	/// decoder's device refuses, returns [`MoqError::UnsupportedConfig`] before requesting the broadcast.
	/// Also fails with [`MoqError::Unsupported`] when [`surface`](MoqVideoDecoderOutput::surface)
	/// is set on a platform or decoder that cannot deliver the surface.
	///
	/// A [disabled](crate::media::MoqVideo::enabled) rendition returns [`MoqError::NotFound`]: no
	/// frames are coming.
	///
	/// The rendition's [`track`](crate::media::MoqVideo::track), or its `id` when unset, is subscribed in the broadcast its
	/// [`broadcast`](crate::media::MoqVideo::broadcast) reference names.
	#[uniffi::constructor]
	pub async fn subscribe(
		broadcast: &MoqBroadcastConsumer,
		config: MoqVideoTrackConfig,
	) -> Result<Arc<MoqVideoConsumer>, MoqError> {
		let MoqVideoTrackConfig {
			id,
			rendition: catalog_video,
			output,
		} = config;
		let reference = catalog_video.broadcast.clone();
		let cfg = video_config(catalog_video)?;
		let mut options = moq_video::decode::Options::default();
		options.estimate = output.estimate;
		let backend = output.backend.map(Into::into).unwrap_or_default();
		(options.decoder.output, options.decoder.backend) = decoder_output(output.surface, HAS_SURFACE, backend)?;

		options.decoder.scale_hint = output.resize.map(|size| moq_video::Size::new(size.width, size.height));
		options.delay = output.delay.map(Into::into).unwrap_or_default();
		options.start = match output.start.unwrap_or_default() {
			crate::media::MoqDecodeStart::Oldest => moq_video::decode::Start::Oldest,
			crate::media::MoqDecodeStart::Latest => moq_video::decode::Start::Latest,
		};

		let consumer = broadcast
			.driver
			.watch(async {
				// Binding can immediately start an on-demand job for a sibling.
				let prepared = moq_video::decode::Consumer::prepare(&cfg, options).await?;
				let binding = broadcast.binding(reference.as_deref())?;
				Ok(prepared.subscribe(&binding, id).await?)
			})
			.await?;

		let delay = Arc::new(AtomicU64::new(nanos(consumer.delay())));
		Ok(Arc::new(MoqVideoConsumer {
			task: crate::ffi::Task::new(VideoConsumerInner {
				consumer,
				delay: delay.clone(),
			})
			.supervised(broadcast.driver.clone()),
			delay,
		}))
	}
}

#[cfg(test)]
mod decode_tests {
	use super::*;
	use crate::media::{MoqContainer, MoqDimensions, MoqVideo};

	/// Codecs and pixel layouts compare and hash by value, and their names are distinct.
	#[test]
	fn selectors_name_compare_and_hash_by_value() {
		use std::collections::HashSet;

		assert_eq!(MoqVideoCodec::h264().name(), "h264");
		assert_eq!(MoqVideoCodec::h265().name(), "h265");
		assert_eq!(MoqVideoCodec::av1().name(), "av1");
		assert_eq!(HashSet::from([MoqVideoCodec::h264(), MoqVideoCodec::h264()]).len(), 1);
		assert_ne!(MoqVideoCodec::h264(), MoqVideoCodec::h265());
		assert_ne!(MoqVideoCodec::h265(), MoqVideoCodec::av1());

		assert_eq!(MoqVideoPixelFormat::i420().name(), "i420");
		assert_eq!(MoqVideoPixelFormat::rgba().name(), "rgba");
		assert_eq!(
			HashSet::from([MoqVideoPixelFormat::rgba(), MoqVideoPixelFormat::rgba()]).len(),
			1
		);
		assert_ne!(MoqVideoPixelFormat::i420(), MoqVideoPixelFormat::rgba());
	}

	/// A catalog rendition whose container the bindings cannot name is refused, not decoded
	/// as some other container.
	#[test]
	fn unknown_container_is_unsupported() {
		let mut video = catalog_video("avc1.64001f");
		video.container = MoqContainer::Unknown;
		assert!(matches!(video_config(video), Err(MoqError::UnsupportedConfig { .. })));
	}

	fn catalog_video(codec: &str) -> MoqVideo {
		MoqVideo {
			start: None,
			end: None,
			timescale: 1000,
			preference: 0,
			label: None,
			broadcast: None,
			track: None,
			codec: codec.to_string(),
			description: None,
			coded: Some(MoqDimensions {
				width: 1280,
				height: 720,
			}),
			display_aspect: None,
			bitrate: None,
			enabled: true,
			framerate: Some(30.0),
			jitter: None,
			container: MoqContainer::Legacy,
		}
	}

	#[test]
	fn catalog_video_keeps_the_advertised_jitter() {
		let mut video = catalog_video("avc1.64001f");
		video.jitter = Some(Duration::from_millis(60));
		let config = video_config(video).unwrap();
		assert_eq!(config.jitter, Some(Duration::from_millis(60)));
	}

	#[test]
	fn video_delay_nanos_saturates_for_ffi() {
		assert_eq!(nanos(Duration::MAX), i64::MAX as u64);
	}

	#[tokio::test]
	async fn unsupported_video_before_sibling_resolution() {
		let origin = crate::origin::MoqOriginProducer::new(Default::default());
		let route = origin.route("catalog".into(), Default::default()).unwrap();
		let _claim = origin.claim("missing".into(), Default::default()).unwrap();
		let catalog = origin.consume().request("catalog".into(), None).await.unwrap();
		// The sibling would wait on the claim. Without an origin even binding it would fail.
		for broadcast in [catalog, route.broadcast().consume().unwrap()] {
			let mut rendition = catalog_video("vp09.02.10.10");
			rendition.broadcast = Some("./missing".into());
			let result = MoqVideoConsumer::subscribe(
				&broadcast,
				MoqVideoTrackConfig {
					id: "video".into(),
					rendition,
					output: MoqVideoDecoderOutput::default(),
				},
			)
			.await;
			assert!(
				matches!(result, Err(MoqError::UnsupportedConfig { .. })),
				"{:?}",
				result.err()
			);
		}
	}

	#[test]
	fn video_config_refuses_disabled_renditions() {
		let mut config = catalog_video("avc1.64001f");
		config.enabled = false;
		config.preference = -1;
		assert!(matches!(video_config(config.clone()), Err(MoqError::NotFound)));
		config.enabled = true;
		assert_eq!(video_config(config).unwrap().preference, -1);
	}

	#[test]
	fn surface_decode_requires_videotoolbox() {
		use moq_video::{Output, decode::Backend};
		assert!(matches!(
			decoder_output(true, false, Backend::Auto),
			Err(MoqError::Unsupported)
		));
		let videotoolbox = Backend::Named("videotoolbox".into());
		for backend in [Backend::Auto, Backend::Hardware, videotoolbox.clone()] {
			assert_eq!(
				decoder_output(true, true, backend).unwrap(),
				(Output::Native, videotoolbox.clone())
			);
		}
		for backend in [Backend::Software, Backend::Named("kodecs-h264".into())] {
			assert!(matches!(
				decoder_output(true, true, backend.clone()),
				Err(MoqError::Unsupported)
			));
			assert_eq!(
				decoder_output(false, false, backend.clone()).unwrap(),
				(Output::Cpu, backend)
			);
		}
	}

	#[test]
	fn video_config_rejects_an_unknown_codec() {
		let error = video_config(catalog_video("nope")).unwrap_err();
		assert!(matches!(error, MoqError::UnsupportedConfig { .. }));
	}
}

#[cfg(test)]
mod finish_tests {
	use super::*;

	#[test]
	fn encoder_config_preserves_exact_rates_and_rejects_invalid_ratios() {
		let output = MoqVideoEncoderOutput {
			codec: MoqVideoCodec::h264(),
			bitrate: None,
			join: None,
			backend: Some(MoqVideoBackend::Software),
			preset: None,
		};
		for (numerator, denominator) in [(30_000, 1001), (60_000, 2002), (24_000, 1001)] {
			let config = video_encoder_config(
				&MoqVideoEncoderInput {
					format: MoqVideoPixelFormat::i420(),
					width: 64,
					height: 48,
					framerate: MoqVideoFrameRate { numerator, denominator },
					color: None,
				},
				&output,
			)
			.unwrap();
			assert_eq!(
				config.framerate,
				moq_video::FrameRate::new(numerator, denominator).unwrap()
			);
			assert_eq!(config.framerate.denominator(), 1001);
		}
		for (numerator, denominator) in [(0, 1), (30_000, 0), (1_000_001, 1)] {
			let error = video_encoder_config(
				&MoqVideoEncoderInput {
					format: MoqVideoPixelFormat::i420(),
					width: 64,
					height: 48,
					framerate: MoqVideoFrameRate { numerator, denominator },
					color: None,
				},
				&output,
			)
			.unwrap_err();
			assert!(matches!(error, MoqError::Video { .. }));
		}
	}

	/// The codec-only encoder every wrapper exposes (`moq.video.Encoder` and
	/// friends): a keyframe opens the stream, `cut` forces the next one, and
	/// `flush` readies the tail without closing it.
	#[tokio::test]
	async fn encoder_emits_keyframes_where_asked() {
		let (width, height) = (64u32, 48u32);
		let encoder = MoqVideoEncoder::open(
			MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::i420(),
				width,
				height,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30_000,
					denominator: 1001,
				},
				color: None,
			},
			MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: Some(500_000),
				join: None,
				backend: Some(MoqVideoBackend::Software),
				preset: None,
			},
		)
		.await
		.unwrap();
		// NTSC frame times, which no microsecond count holds exactly.
		let ntsc = |i: u64| MoqTimestamp {
			value: i * 1001,
			scale: Some(30_000),
		};
		let picture = |i: u64| MoqVideoFrame {
			timestamp: ntsc(i),
			data: vec![(i * 40) as u8; (width * height * 3 / 2) as usize],
		};

		let mut packets = Vec::new();
		let receive = |packets: &mut Vec<MoqVideoPacket>| {
			while let Some(packet) = encoder.receive().unwrap() {
				packets.push(packet);
			}
		};
		for i in 0..3 {
			encoder.encode(picture(i)).await.unwrap();
			receive(&mut packets);
		}
		encoder.flush().await.unwrap();
		receive(&mut packets);
		encoder.set_bitrate(250_000).await.unwrap();
		encoder.cut().await.unwrap();
		encoder.encode(picture(3)).await.unwrap();
		encoder.flush().await.unwrap();
		receive(&mut packets);

		let keyframes: Vec<MoqTimestamp> = packets.iter().filter(|p| p.keyframe).map(|p| p.timestamp).collect();
		assert_eq!(packets.len(), 4, "one access unit per picture");
		assert_eq!(keyframes, [ntsc(0), ntsc(3)], "keyframes at the start and the cut");
		assert!(packets.iter().all(|p| !p.data.is_empty()), "an empty access unit");
		assert!(encoder.receive().unwrap().is_none(), "flush readied everything");
	}
}

#[cfg(test)]
mod rung_tests {
	use super::*;

	fn input() -> MoqVideoEncoderInput {
		MoqVideoEncoderInput {
			format: MoqVideoPixelFormat::i420(),
			width: 320,
			height: 240,
			framerate: MoqVideoFrameRate {
				numerator: 30,
				denominator: 1,
			},
			color: None,
		}
	}

	fn output(bitrate: u64) -> MoqVideoEncoderOutput {
		MoqVideoEncoderOutput {
			codec: MoqVideoCodec::h264(),
			bitrate: Some(bitrate),
			join: None,
			backend: Some(MoqVideoBackend::Software),
			preset: None,
		}
	}

	struct Ladder {
		broadcast: Arc<crate::producer::MoqBroadcastProducer>,
		low: Arc<MoqVideoProducer>,
		high: Arc<MoqVideoProducer>,
	}

	async fn ladder() -> Ladder {
		let estimate = moq_net::bandwidth::Producer::new();
		let bandwidth = Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
			estimate.consume(),
		)));
		let broadcast = crate::producer::MoqBroadcastProducer::new().unwrap();
		let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		let publish = |track: &str, bitrate, lower| {
			MoqVideoProducer::open(
				&catalog,
				MoqVideoProducerOptions {
					input: input(),
					output: output(bitrate),
					track: Some(track.into()),
					bandwidth: Some(bandwidth.clone()),
					lower,
				},
			)
		};
		let low = publish("low", 500_000, None).await.unwrap();
		let high = publish("high", 2_000_000, Some(low.clone())).await.unwrap();
		Ladder { broadcast, low, high }
	}

	/// A call still in flight when its handle drops keeps the broadcast announced until it releases
	/// the producer, and a close lets go at once though the call still holds it.
	#[tokio::test]
	async fn a_call_in_flight_keeps_the_broadcast_announced() {
		let origin = crate::origin::MoqOriginProducer::new(Default::default());
		let consumer = origin.consume();
		for closed in [false, true] {
			let route = origin.route("live".into(), Default::default()).unwrap();
			let catalog = crate::media::MoqMediaCatalogProducer::new(route.broadcast()).unwrap();
			let options = MoqVideoProducerOptions {
				input: input(),
				output: output(500_000),
				track: None,
				bandwidth: None,
				lower: None,
			};
			let video = MoqVideoProducer::open(&catalog, options).await.unwrap();
			drop((route, catalog));
			let call = video.lease().unwrap();
			if closed {
				video.close();
			}
			drop(video);
			assert_eq!(consumer.request("live".into(), None).await.is_err(), closed);
			drop(call);
			let resolved = consumer.request("live".into(), None).await;
			assert!(resolved.is_err(), "the route outlived the call");
		}
	}

	async fn priority(broadcast: &crate::producer::MoqBroadcastProducer, track: &str) -> i8 {
		let track = broadcast
			.consume()
			.unwrap()
			.subscribe_track(track.into(), None)
			.await
			.unwrap();
		track.info().priority
	}

	/// A rung sits one priority below its lower rendition, so the allocator fills that first.
	#[tokio::test]
	async fn a_rung_takes_the_priority_below_its_lower() {
		let ladder = ladder().await;
		assert_eq!(priority(&ladder.broadcast, "low").await, hang::catalog::PRIORITY.video);
		assert_eq!(
			priority(&ladder.broadcast, "high").await,
			hang::catalog::PRIORITY.video - 1
		);
	}

	/// A rung needs an allocator to follow and a ceiling above its lower rendition's.
	#[tokio::test]
	async fn a_rung_without_a_band_or_a_grant_is_refused() {
		let ladder = ladder().await;
		let catalog = crate::media::MoqMediaCatalogProducer::new(ladder.broadcast.clone()).unwrap();
		let below = MoqVideoProducer::open(
			&catalog,
			MoqVideoProducerOptions {
				input: input(),
				output: output(400_000),
				track: Some("below".into()),
				bandwidth: Some(Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::unlimited()))),
				lower: Some(ladder.low.clone()),
			},
		);
		assert!(below.await.is_err());
		let ungranted = MoqVideoProducer::open(
			&catalog,
			MoqVideoProducerOptions {
				input: input(),
				output: output(4_000_000),
				track: Some("ungranted".into()),
				bandwidth: None,
				lower: Some(ladder.high.clone()),
			},
		);
		assert!(ungranted.await.is_err());
		let names = ladder
			.broadcast
			.with_state(|state| Ok(state.catalog.snapshot().video.renditions.len()))
			.unwrap();
		assert_eq!(names, 2, "a refused rung advertised a track");
	}

	fn picture() -> MoqVideoFrame {
		MoqVideoFrame {
			timestamp: MoqTimestamp {
				value: 0,
				scale: Some(1_000_000),
			},
			data: vec![0x80; 320 * 240 * 3 / 2],
		}
	}

	/// A call while another holds the producer fails with `Busy` rather than queueing a frame,
	/// and the producer serves the next call once the first hands it back.
	#[tokio::test]
	async fn one_call_at_a_time() {
		let ladder = ladder().await;
		let held = ladder.low.lease().unwrap();
		assert!(matches!(ladder.low.name(), Err(MoqError::Busy)));
		assert!(matches!(ladder.low.applied(), Err(MoqError::Busy)));
		assert!(matches!(ladder.low.write(picture()).await, Err(MoqError::Busy)));
		assert!(matches!(ladder.low.cut().await, Err(MoqError::Busy)));
		assert!(ladder.low.demand().is_ok(), "demand reads through a call");
		assert!(ladder.low.rung().is_ok(), "a rung above can open on it through a call");
		assert!(ladder.low.reservation().is_some(), "the claim reads through a call");
		drop(held);
		ladder.low.write(picture()).await.unwrap();
	}

	/// The published track's demand, which errors once every producer of the track is gone.
	fn track_demand(producer: &MoqVideoProducer) -> moq_net::track::Demand {
		match &*producer.phase.lock().unwrap() {
			VideoPhase::Idle(producer) => producer.demand(),
			_ => unreachable!("idle before the call"),
		}
	}

	/// Wait until the track closed, which it does only once its last producer clone dropped.
	async fn track_closed(mut demand: moq_net::track::Demand) {
		while demand.wanted_changed().await.is_ok() {}
	}

	/// A call the codec never answers, standing in for an encode a close interrupts.
	fn stuck_call(producer: &MoqVideoProducer) -> tokio::task::JoinHandle<Result<(), MoqError>> {
		let lease = producer.lease().unwrap();
		tokio::spawn(lease.call(|lease| async move {
			let _lease = lease;
			std::future::pending::<Result<(), MoqError>>().await
		}))
	}

	/// A broadcast close during a call stops the call, which releases the producer it holds, so
	/// the track ends without waiting on the codec and the handle is closed.
	#[tokio::test]
	async fn a_close_during_a_call_releases_the_track() {
		let ladder = ladder().await;
		let demand = track_demand(&ladder.low);
		let call = stuck_call(&ladder.low);
		crate::producer::Child::close(&*ladder.low.phase);
		assert!(matches!(ladder.low.write(picture()).await, Err(MoqError::Closed)));
		assert!(matches!(ladder.low.demand(), Err(MoqError::Closed)));
		assert!(matches!(ladder.low.rung(), Err(MoqError::Closed)));
		assert!(matches!(call.await.unwrap(), Err(MoqError::Closed)));
		track_closed(demand).await;
		assert!(matches!(ladder.low.write(picture()).await, Err(MoqError::Closed)));
	}

	/// Closing the handle itself releases its track and claim, and again does nothing.
	#[tokio::test]
	async fn closing_the_handle_releases_its_track() {
		let ladder = ladder().await;
		let demand = track_demand(&ladder.low);
		let reservation = ladder.low.reservation().unwrap();
		ladder.low.close();
		ladder.low.close();
		track_closed(demand).await;
		assert!(reservation.rate().is_none());
		assert!(ladder.low.reservation().is_none());
		assert!(matches!(ladder.low.write(picture()).await, Err(MoqError::Closed)));
		assert!(matches!(ladder.low.finish(None).await, Err(MoqError::Closed)));
	}

	/// An encoder closed mid-call stays closed, and the call releases the codec it holds rather
	/// than handing it back.
	#[tokio::test]
	async fn an_encoder_closed_during_a_call_stays_closed() {
		let encoder = MoqVideoEncoder::open(input(), output(500_000)).await.unwrap();
		let held = encoder.lease().unwrap();
		encoder.close();
		assert!(matches!(encoder.encode(picture()).await, Err(MoqError::Closed)));
		drop(held);
		assert!(matches!(*encoder.inner.lock().unwrap(), SinkPhase::Closed));
		assert!(matches!(encoder.receive(), Err(MoqError::Closed)));
	}

	/// Closing an idle encoder releases its codec there, and again does nothing.
	#[tokio::test]
	async fn an_idle_encoder_closes() {
		let encoder = MoqVideoEncoder::open(input(), output(500_000)).await.unwrap();
		encoder.close();
		encoder.close();
		assert!(matches!(encoder.name(), Err(MoqError::Closed)));
		assert!(matches!(encoder.applied(), Err(MoqError::Closed)));
		assert!(matches!(*encoder.inner.lock().unwrap(), SinkPhase::Closed));
		assert!(matches!(encoder.encode(picture()).await, Err(MoqError::Closed)));
	}

	/// A close still releases the track of a call whose handle was released while it ran.
	#[tokio::test]
	async fn a_close_reaches_a_call_its_handle_left() {
		let Ladder {
			broadcast,
			low,
			high: _high,
		} = ladder().await;
		let demand = track_demand(&low);
		let call = stuck_call(&low);
		drop(low);
		broadcast.close().unwrap();
		assert!(matches!(call.await.unwrap(), Err(MoqError::Closed)));
		track_closed(demand).await;
	}

	/// A close releases an idle producer's track, while its handle and the rung above it live on.
	#[tokio::test]
	async fn a_close_releases_an_idle_track() {
		let ladder = ladder().await;
		let low = track_demand(&ladder.low);
		let high = track_demand(&ladder.high);
		ladder.broadcast.close().unwrap();
		track_closed(low).await;
		track_closed(high).await;
		assert!(matches!(ladder.low.write(picture()).await, Err(MoqError::Closed)));
	}

	/// A caller that stops waiting abandons only its wait: the call finishes on the runtime and
	/// hands the producer back, so a later write encodes instead of finding the codec cancelled.
	#[tokio::test]
	async fn an_abandoned_call_leaves_the_producer_usable() {
		let ladder = ladder().await;
		let mut write = Box::pin(ladder.low.write(picture()));
		let _ = std::future::poll_fn(|cx| std::task::Poll::Ready(write.as_mut().poll(cx))).await;
		drop(write);
		loop {
			match ladder.low.write(picture()).await {
				// The abandoned call still holds the producer.
				Err(MoqError::Busy) => tokio::task::yield_now().await,
				written => break written.unwrap(),
			}
		}
	}

	/// A codec-only encoder takes one call at a time too.
	#[tokio::test]
	async fn encoder_takes_one_call_at_a_time() {
		let encoder = MoqVideoEncoder::open(input(), output(500_000)).await.unwrap();
		let held = encoder.lease().unwrap();
		assert!(matches!(encoder.name(), Err(MoqError::Busy)));
		assert!(matches!(encoder.applied(), Err(MoqError::Busy)));
		assert!(matches!(encoder.encode(picture()).await, Err(MoqError::Busy)));
		assert!(matches!(encoder.receive(), Err(MoqError::Busy)));
		drop(held);
		encoder.encode(picture()).await.unwrap();
	}

	/// A call that panics releases the sink for good, so later calls read `Closed`, not a `Busy`
	/// that would have a caller retry forever.
	#[tokio::test]
	async fn encoder_released_by_a_panic_is_closed() {
		let encoder = MoqVideoEncoder::open(input(), output(500_000)).await.unwrap();
		let held = encoder.lease().unwrap();
		std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
			let _held = held;
			panic!("codec call panicked");
		}))
		.unwrap_err();
		assert!(matches!(encoder.receive(), Err(MoqError::Closed)));
		assert!(matches!(encoder.encode(picture()).await, Err(MoqError::Closed)));
	}
}

//! Video encoder front end.
//!
//! Accepts raw [`Frame`]s and delegates the actual encode to a
//! [`Backend`](super::backend::Backend). The resulting frames carry the framing
//! the catalog importer for [`Config::codec`] expects: Annex-B for H.264
//! (`moq_mux::codec::h264`) and H.265 (`moq_mux::codec::h265`), or OBUs for AV1
//! (`moq_mux::codec::av1`).

use std::marker::PhantomData;
use std::rc::Rc;

use super::Encoded;
use super::backend;
use crate::{Color, Device, Error, Frame, FrameRate, I420, Size, Surface};

/// Output video codec. `#[non_exhaustive]` so new codecs can be added without
/// breaking external `match`es.
///
/// Not every codec has a backend on every platform: H.265 and AV1 are
/// hardware-only. Building an [`Encoder`] returns
/// [`Error::NoEncoder`](crate::Error::NoEncoder) when nothing can encode the
/// requested codec on this machine, or
/// [`Error::BelowMinimum`](crate::Error::BelowMinimum) when the picture is smaller
/// than a driver encodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
	/// H.264 / AVC, Annex-B with in-band SPS/PPS, published as avc3 with no
	/// description. The widest
	/// support and the default.
	#[default]
	H264,
	/// H.265 / HEVC, Annex-B with in-band VPS/SPS/PPS, published as hev1
	/// with no description.
	H265,
	/// AV1 Main profile, low-overhead OBUs with a sequence header on every
	/// keyframe, published as av01 with no description. Hardware-only
	/// (Linux VA-API or V4L2 on a Jetson Orin with NVENC).
	///
	/// AV1 cannot crop, so an encoder that codes whole blocks refuses a size
	/// that is not a multiple of them.
	Av1,
}

impl Codec {
	/// The codec's lowercase name, such as `h264`.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::H264 => "h264",
			Self::H265 => "h265",
			Self::Av1 => "av1",
		}
	}
}

impl std::fmt::Display for Codec {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Parses the lowercase name [`Codec::as_str`] writes.
impl std::str::FromStr for Codec {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"h264" => Ok(Self::H264),
			"h265" => Ok(Self::H265),
			"av1" => Ok(Self::Av1),
			other => Err(Error::UnsupportedConfig(format!("unknown video codec: {other}"))),
		}
	}
}

/// Which encoder implementation to use. `#[non_exhaustive]` so new selection
/// strategies can be added without breaking external `match`es.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
	/// Prefer a platform hardware encoder, falling back to software for H.264.
	#[default]
	Auto,
	/// Hardware only; error if none is available.
	Hardware,
	/// Software only, for H.264: OpenH264 (`openh264` feature), or the slower
	/// pure-Rust kodecs-h264 (`kodecs-h264-encode` feature).
	Software,
	/// A specific backend by name, e.g. `"videotoolbox"`, `"mediacodec"`,
	/// `"nvenc"`, `"vaapi"`, `"vulkan"`, `"v4l2"`, `"openh264"`, or `"kodecs-h264"`.
	Named(String),
}

/// How an encoder trades latency for compression at the configured bitrate.
///
/// Bitrate is set separately, via [`Config::bitrate`]. Presets differ in the
/// codec effort spent per frame and the buffering the backend allows. Each
/// backend maps a preset onto the controls it actually has, so two presets can
/// apply the same controls on one backend, and some backends cannot rule out
/// frame reordering or queueing: V4L2 leaves both to the driver, and
/// MediaCodec's no-B-frame setting is only a hint. The encoder logs the
/// controls that took effect at debug level when it opens. A preset describes the encoder alone, not keyframe join time, transport delay,
/// or viewer playout.
///
/// `#[non_exhaustive]` so a later policy can be added without breaking a
/// `match`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Preset {
	/// The least per-frame encode time and buffering the backend supports.
	#[default]
	LowLatency,
	/// More codec effort per frame for better compression.
	Balanced,
	/// The most codec effort the backend spends without queueing frames.
	Quality,
}

/// Whether rate control may drop a frame to hold [`Config::bitrate`].
///
/// Some backends hold the cap by coding a frame that does not fit under it to
/// nothing (openh264, VideoToolbox, and some V4L2 and MediaCodec drivers), so the
/// frame produces no access unit; others raise the quantizer instead. Each
/// backend maps this onto its own control, and [`Applied::frame_drops`] reports
/// what it rules out.
///
/// Covers rate control only. A caller that hands frames in faster than the
/// encoder takes them still decides which ones to skip.
///
/// `#[non_exhaustive]` so a later policy can be added without breaking a
/// `match`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FrameDrops {
	/// Rate control may drop a frame to hold the cap, as each backend does by
	/// default.
	#[default]
	Allowed,
	/// Rate control codes every frame: each one passed to
	/// [`Encoder::encode`] yields an access unit. The cap becomes the target the
	/// quantizer aims at, and the stream runs over it while a scene needs more
	/// than the cap at the coarsest quantizer [`Config::qp`] allows.
	///
	/// A guarantee: a backend that cannot confirm it refuses to open, so
	/// [`Backend::Auto`] falls past it to one that can, [`Backend::Hardware`]
	/// fails when no hardware can, and [`Backend::Named`] fails with the reason.
	/// openh264, VA-API, NVENC, and VideoToolbox confirm it, and V4L2 where the
	/// driver takes a frame-skip control; Media Foundation and MediaCodec, which
	/// can only ask, refuse it. VideoToolbox's rests on measurement rather than
	/// on Apple's word.
	Never,
}

/// The latency and compression controls a backend actually applied at open.
///
/// A report, not a request: a backend that has no distinct mapping for the
/// requested [`Preset`] names the one whose controls it did apply, and one that
/// could not confirm the controls a preset needs names none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Applied {
	/// The preset whose controls took effect, or `None` when the backend could
	/// not confirm them (a refused or advisory low-latency setting).
	pub preset: Option<Preset>,
	/// The backend controls that took effect, for display, e.g.
	/// `"p1, low-latency tuning, no B-frames, CQ 30 under the cap, 3-frame VBV, no frame skipping"`.
	/// Not a parse target.
	pub controls: String,
	/// Whether [`Encoder::cut`] can force a group boundary; one that cannot (a V4L2
	/// driver without the force-keyframe control) refuses every cut.
	pub cut: bool,
	/// Whether rate control may drop a frame: [`FrameDrops::Never`] when the
	/// backend rules drops out, whether asked to or by design (VA-API and NVENC
	/// never drop), and [`FrameDrops::Allowed`] when it may. Always `Never` when
	/// [`Config::frame_drops`] asked for it, since a backend that cannot confirm
	/// it refuses to open.
	pub frame_drops: FrameDrops,
}

impl Applied {
	// A confirmed preset disables frame reordering even when the bitstream omits its bound.
	pub(crate) fn reorder(&self, parsed: Option<u8>) -> Option<u8> {
		self.preset.map(|_| 0).or(parsed)
	}

	// A confirmed preset neither reorders nor queues frames, so a frame trails the others by no more
	// than its own encode, which the player's frame term already covers: the catalog `delay` is a
	// known zero rather than one to measure. An unconfirmed one leaves it to measurement.
	fn delay(&self) -> Option<std::time::Duration> {
		self.preset.map(|_| std::time::Duration::ZERO)
	}

	/// A report that `preset` took effect through `controls`.
	#[cfg(any(
		apple,
		feature = "openh264",
		feature = "kodecs-h264-encode",
		all(
			target_os = "linux",
			any(feature = "nvidia", feature = "vaapi", feature = "vulkan-video")
		)
	))]
	pub(crate) fn new(preset: Preset, controls: impl Into<String>) -> Self {
		Self {
			preset: Some(preset),
			controls: controls.into(),
			// The encoder reports `cut` from the backend's `can_cut`.
			cut: false,
			frame_drops: FrameDrops::Allowed,
		}
	}

	/// A report of `controls` that were requested but that the backend cannot
	/// confirm, so no preset is claimed.
	#[cfg(any(
		target_os = "windows",
		all(target_os = "android", feature = "mediacodec"),
		all(target_os = "linux", feature = "v4l2")
	))]
	pub(crate) fn unconfirmed(controls: impl Into<String>) -> Self {
		Self {
			preset: None,
			controls: controls.into(),
			cut: false,
			frame_drops: FrameDrops::Allowed,
		}
	}

	/// The same report, stating whether rate control may drop a frame.
	#[cfg(any(
		apple,
		feature = "openh264",
		feature = "kodecs-h264-encode",
		all(target_os = "linux", any(feature = "nvidia", feature = "vaapi", feature = "v4l2")),
		test
	))]
	pub(crate) fn with_frame_drops(self, frame_drops: FrameDrops) -> Self {
		Self { frame_drops, ..self }
	}
}

/// The quantizers an encoder's rate control may pick between, on the H.264 and
/// H.265 scale of 0 (finest) to 51 (coarsest) for every codec. An AV1 encoder
/// takes the index on its own 0 to 255 scale whose step is nearest, never the
/// lossless 0.
///
/// The rate control holds the stream to [`Config::bitrate`] by moving the
/// quantizer; these bounds stop it short on either side. The floor
/// ([`min`](Self::min)) is the quality a calm scene settles at, so it spends
/// less than the cap rather than buying detail no one sees. The ceiling
/// ([`max`](Self::max)) bounds how blurry any frame can get: a frame the cap
/// cannot code that finely spends more than the cap instead. Without one, a
/// keyframe of a still, detailed picture such as a screen share is held to a
/// few frames of the cap and can come out as a blur that the next second of
/// frames clears.
///
/// [`Encoder::new`] refuses a bound above 51 or a floor above the ceiling. A
/// ceiling below the backend's own floor lowers that floor to it, unless the
/// backend cannot hold the ceiling, in which case the floor stays where it
/// was. [`Applied`]'s controls name the bounds that took effect, and a backend
/// that can only ask for them says so there.
///
/// Each backend applies them through its own control:
///
/// - openh264: its QP range. It never codes finer than 12: it raises a lower
///   floor to 12 and refuses a lower ceiling. It holds the cap by skipping
///   frames, so under a ceiling a scene the cap cannot afford both loses frames
///   and runs somewhat over the cap (noise under 500 kbit/s spent 560 with a
///   ceiling of 34, against 415 without). Under [`FrameDrops::Never`] it skips
///   none and runs further over instead.
/// - VideoToolbox: `MinAllowedFrameQP` (macOS 13 and iOS 16) and
///   `MaxAllowedFrameQP` (macOS 12 and iOS 15), where the session lists them.
///   Apple says it may drop a frame to hold the cap under a ceiling; under
///   [`FrameDrops::Never`], which leaves only the average set, it was measured
///   coding every frame and running over the cap instead.
/// - Media Foundation: `CODECAPI_AVEncVideoMinQP` and `CODECAPI_AVEncVideoMaxQP`,
///   where the encoder supports them. A ceiling or a floor other than 24
///   outside the range the encoder advertises fails at open. A floor of 24,
///   the default, is never checked, even when set, so it opens wherever the
///   default always has.
/// - NVENC: the minimum and maximum QP for every frame type, under its constant
///   quality target.
/// - VA-API: the rate control parameters' minimum and maximum QP. It refuses
///   a ceiling of 0, which libva reads as no ceiling. [`Applied`] names AV1's
///   bounds as `qindex`.
/// - V4L2: `V4L2_CID_MPEG_VIDEO_H264_MIN_QP` and `MAX_QP`, read back from the
///   driver, which may clamp them to its range. A Jetson takes them through its
///   own `QP_RANGE` control for all codecs, which cannot be read back.
/// - MediaCodec: `video-qp-min` and `video-qp-max`, which Android 12 (API 31)
///   added and a codec may ignore. The codec's floor cannot be read before it
///   starts, so a ceiling alone also asks for a floor of 0.
///
/// `#[non_exhaustive]`: start from the default and set the bounds you need.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Qp {
	/// The finest quantizer the rate control may pick, or `None` for the
	/// backend's own floor, tuned so a talking head stays transparent under the
	/// cap: 22 for openh264, 25 (H.264) or 23 (H.265) for VideoToolbox, 24 for
	/// Media Foundation and VA-API (an index of 32 on AV1's own scale).
	/// NVENC holds a constant quality target
	/// instead, and V4L2 and MediaCodec keep the driver's floor.
	///
	/// Lower it to let the rate control code a picture finer when the cap
	/// allows. What that costs depends on the content: a detailed calm scene
	/// spends more of the cap, while very simple content can come out smaller
	/// and cheaper to encode and decode.
	pub min: Option<u8>,
	/// The coarsest quantizer the rate control may pick, or `None` to let it go
	/// as coarse as the cap needs. Set it where a sharp picture matters more
	/// than holding the bitrate. The catalog still advertises the cap, which
	/// the stream may then spend past.
	pub max: Option<u8>,
}

impl Qp {
	/// The coarsest quantizer H.264 and H.265 define.
	pub(crate) const LIMIT: u8 = 51;

	/// The AV1 quantizer index (`base_q_idx`) for each H.264 QP: the 8-bit AC
	/// quantizer step (AV1 spec 7.12.2, in eighths) nearest H.264's
	/// `2^((QP - 4) / 6)`, so a [`Qp`] bound means the same coarseness in every codec
	/// and both scales end at the same step. Never 0, which AV1 codes losslessly.
	#[cfg(all(target_os = "linux", any(feature = "v4l2", feature = "vaapi")))]
	pub(super) fn av1_index(qp: u8) -> u8 {
		const QINDEX: [u8; Qp::LIMIT as usize + 1] = [
			1, 1, 1, 1, 1, 2, 3, 4, 6, 7, 9, 11, 13, 16, 18, 22, 25, 29, 33, 38, 44, 50, 57, 65, 74, 84, 95, 101, 108,
			116, 123, 130, 137, 143, 150, 156, 163, 169, 176, 182, 188, 194, 201, 207, 213, 219, 225, 231, 237, 243,
			249, 255,
		];
		QINDEX[usize::from(qp.min(Self::LIMIT))]
	}

	/// Sets [`Self::min`], returning `self` for chaining.
	pub fn with_min(mut self, min: impl Into<Option<u8>>) -> Self {
		self.min = min.into();
		self
	}

	/// Sets [`Self::max`], returning `self` for chaining.
	pub fn with_max(mut self, max: impl Into<Option<u8>>) -> Self {
		self.max = max.into();
		self
	}

	/// Refuses a bound past 51, the coarsest quantizer H.264 and H.265 define, or a
	/// floor above the ceiling: bounds no backend opens with. [`Encoder::new`] checks
	/// them itself, so call this only to refuse them before an encoder opens.
	pub fn validate(&self) -> Result<(), Error> {
		if let Some(bound) = [self.min, self.max]
			.into_iter()
			.flatten()
			.find(|&bound| bound > Self::LIMIT)
		{
			return Err(Error::UnsupportedConfig(format!(
				"QP {bound} is past the coarsest quantizer, {}",
				Self::LIMIT
			)));
		}
		if let (Some(min), Some(max)) = (self.min, self.max)
			&& min > max
		{
			return Err(Error::UnsupportedConfig(format!(
				"a QP floor of {min} above a ceiling of {max}"
			)));
		}
		Ok(())
	}

	/// The floor and ceiling a backend whose own floor is `floor` applies:
	/// the ceiling defaults to [`Self::LIMIT`], and pulls the floor down to it.
	/// Clamped as well, for a backend opened without [`Encoder::new`]'s check.
	#[cfg_attr(
		not(any(
			feature = "openh264",
			apple,
			target_os = "windows",
			all(target_os = "linux", any(feature = "vaapi", feature = "vulkan-video"))
		)),
		expect(dead_code, reason = "only the backends with a floor of their own resolve one")
	)]
	pub(crate) fn resolve(&self, floor: u8) -> (u8, u8) {
		let max = self.max.unwrap_or(Self::LIMIT).min(Self::LIMIT);
		(self.min.unwrap_or(floor).min(max), max)
	}
}

/// Encoder configuration. `width` / `height` / `framerate` are the encoded
/// output; external Vulkan frames are scaled by the backend on their GPU.
///
/// `#[non_exhaustive]`: build via [`Config::new`] and set the optional fields,
/// so future knobs don't break callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Encoded width in pixels.
	pub width: u32,
	/// Encoded height in pixels.
	pub height: u32,
	/// Encoded frame rate.
	pub framerate: FrameRate,
	/// The rendition's cap: the highest bitrate the encoder is configured for. `None` derives
	/// [`resolved_bitrate`](Self::resolved_bitrate)'s default from the size, frame rate, and codec.
	pub bitrate: Option<moq_net::bandwidth::Rate>,
	/// The time between join points: a keyframe (an IDR with its parameter sets
	/// in band) opens a group this often, so a subscriber joining mid-stream waits
	/// at most this long for a picture it can decode. [`Encoder::cut`] opens one
	/// sooner. Rounded to whole frames at `framerate`, never below one; see
	/// [`effective_join`](Self::effective_join). Measured by the frames'
	/// timestamps on a backend that can cut, so a source running slower than
	/// `framerate` still opens a group this often, overshooting by less than one of
	/// its frames. [`Encoder::new`] refuses zero. Defaults to two seconds.
	pub join: std::time::Duration,
	/// Output codec. Defaults to [`Codec::H264`].
	pub codec: Codec,
	/// Which encoder implementation to use. Defaults to [`Backend::Auto`].
	pub backend: Backend,
	/// How the encoder trades latency for compression. Defaults to
	/// [`Preset::LowLatency`].
	pub preset: Preset,
	/// Whether rate control may drop a frame to hold the cap. Defaults to
	/// [`FrameDrops::Allowed`], each backend's own behavior.
	///
	/// With [`FrameDrops::Never`] the catalog still advertises the cap as the
	/// rendition's bitrate, as the target the stream runs over only while a
	/// scene needs more than the cap at the coarsest quantizer [`Config::qp`]
	/// allows. A backend that cannot rule drops out refuses to open, so
	/// selection falls past it; see [`FrameDrops::Never`].
	pub frame_drops: FrameDrops,
	/// The quantizers the rate control may pick between. The default keeps each
	/// backend's own floor and no ceiling; see [`Qp`].
	pub qp: Qp,
	/// The color space of the input frames, declared in the bitstream's VUI so a
	/// decoder doesn't have to guess. Media Foundation fills it in for H.264 when
	/// the driver omits it; its H.265 drivers may still leave the decoder to infer
	/// the space from the picture size. `None` uses
	/// [`Color::infer`] for the encoder size, as
	/// [`Surface::rgba`](crate::Surface::rgba) does for its input size.
	///
	/// Before opening the encoder, set this to the first frame's
	/// [`Surface::color`](crate::Surface::color) when known. Decoded, resized,
	/// or explicitly converted frames can carry a different color space.
	/// [`Encoder::encode`] rejects a mismatched label with [`Error::ColorMismatch`].
	pub color: Option<Color>,
	/// Scale frames that arrive at another size to the encoded size, rather than
	/// refusing them. `None` (the default) refuses them.
	///
	/// The scale runs wherever the encoder does, which for a
	/// [`Sink`](super::Sink) is its own thread: a caller fanning one decoded
	/// picture out to several encoders (a transcode ladder) hands each the
	/// native frame and keeps the per-encoder pixel work off its own threads.
	/// External Vulkan inputs the backend scales on the GPU are left to it.
	///
	/// A scaled frame keeps its source's space, and an unlabelled one is labelled
	/// with what [`Color::infer`] guesses for its original size. Set
	/// [`color`](Self::color) to match, or a frame scaled across 576 lines is
	/// refused with [`Error::ColorMismatch`].
	///
	/// It also lets an encoder that cannot code this exact size settle on the
	/// nearest one below that it can, which [`Encoder::size`] reports: AV1 has no
	/// cropping, so a GPU that codes whole blocks refuses other sizes otherwise.
	pub resize: Option<crate::resize::Config>,
	/// External Vulkan input device, required before opening a GPU-only encoder.
	/// `None` retains selection for CPU and native decoder/capture surfaces.
	#[cfg(target_os = "linux")]
	pub input: Option<crate::frame::vulkan::Device>,
	/// The DXGI adapter that owns the exported texture. CPU frames have no affinity.
	#[cfg(target_os = "windows")]
	pub(crate) adapter_luid: Option<u64>,
	/// The hardware the encoder opens. [`Device::Auto`] (the default) picks
	/// one: VA-API the first render node that encodes, decodes, and scales, so a
	/// DMA-BUF moves between them without a copy; NVENC the first CUDA device, or
	/// the one behind
	#[cfg_attr(target_os = "linux", doc = "[`input`](Self::input);")]
	#[cfg_attr(not(target_os = "linux"), doc = "`input`;")]
	/// V4L2 the first node that encodes H.264, which a driver whose format
	/// enumeration is wrong can defeat.
	///
	/// A render node an NVIDIA driver runs that is not the device behind
	/// `input` is refused.
	pub device: Device,
}

impl Config {
	/// A config encoding `width` x `height` at `framerate`, with the default
	/// codec, join, and bitrate.
	pub fn new(width: u32, height: u32, framerate: FrameRate) -> Self {
		Self {
			width,
			height,
			framerate,
			bitrate: None,
			join: std::time::Duration::from_secs(2),
			codec: Codec::default(),
			backend: Backend::Auto,
			preset: Preset::default(),
			frame_drops: FrameDrops::default(),
			qp: Qp::default(),
			color: None,
			resize: None,
			#[cfg(target_os = "linux")]
			input: None,
			#[cfg(target_os = "windows")]
			adapter_luid: None,
			device: Device::Auto,
		}
	}

	/// The encoded resolution.
	pub fn size(&self) -> Size {
		Size::new(self.width, self.height)
	}

	/// The time between join points the encoder holds to: [`join`](Self::join)
	/// rounded to whole frames at `framerate`, the value a catalog declares.
	pub fn effective_join(&self) -> std::time::Duration {
		// Rounded up, since a catalog declares it as the longest group.
		let nanos = (u128::from(self.keyframe_interval()) * 1_000_000_000 * u128::from(self.framerate.denominator()))
			.div_ceil(u128::from(self.framerate.numerator()));
		std::time::Duration::from_nanos(nanos.try_into().unwrap_or(u64::MAX))
	}

	/// Frames between keyframes at `framerate`: [`join`](Self::join) rounded to
	/// the nearest frame, and never below one, since a positive join shorter than
	/// a frame still opens a group per frame. Each backend keys on this count, and
	/// the encoder keys sooner when the timestamps reach it first.
	pub(crate) fn keyframe_interval(&self) -> u32 {
		self.framerate.frames(self.join).max(1)
	}

	/// The catalog rendition an encoder for this config produces.
	///
	/// Resolved by opening a throwaway encoder and encoding one frame, so the profile, level, and
	/// constraints are the ones this machine writes into the bitstream rather than a guess. The
	/// backend picks all three itself (VideoToolbox asks for High, openh264 leaves it at Baseline,
	/// VAAPI writes Main) and its choice depends on the config it opened with, so reading them back
	/// is the only way to know.
	///
	/// This is what lets a track be advertised before it carries anything: a subscriber can only
	/// discover a track the catalog names, and an on-demand encoder only encodes once a subscriber
	/// arrives. Publishing the probed rendition breaks that cycle without publishing a claim that
	/// has to be corrected later, since it already says what the first keyframe will say.
	///
	/// Opens an encoder and reads its parameter sets, encoding a test frame when
	/// necessary. Call it before opening the encoder you will actually use, so
	/// the two never hold a codec session at once.
	///
	/// # Errors
	///
	/// Fails when this machine cannot encode the config at all, which makes it a fail-fast check:
	/// better here than on the first frame of a track that is already advertised.
	pub async fn probe(&self) -> Result<hang::catalog::VideoConfig, Error> {
		let mut sink = super::Sink::open(self).await?;
		#[cfg(all(target_os = "linux", feature = "vulkan-video"))]
		if let Some(headers) = sink.parameter_sets() {
			return self.probed_rendition(&sink, headers);
		}
		// Mid-gray, since the picture only has to make the encoder emit its parameter sets.
		let size = self.size();
		// Labelled, since a backend that settles on another size scales it.
		let i420 = crate::I420::new(size, vec![0x80u8; crate::I420::len(size)?])?.with_color(self.resolved_color());
		let frame = Frame::new(moq_net::Timestamp::from_micros(0)?, crate::Surface::I420(i420));
		self.probe_sink(&mut sink, frame).await
	}

	/// [`probe`](Self::probe), encoding `frame` rather than a CPU picture and handing back the
	/// throwaway encoder, so the probe also proves the encoder reads that kind of surface.
	#[cfg(feature = "render")]
	pub(crate) async fn probe_frame(&self, frame: Frame) -> Result<(hang::catalog::VideoConfig, super::Sink), Error> {
		// A `Sink` rather than an `Encoder`: this runs on whatever executor thread the caller is on,
		// and the Windows backend's COM apartment has to be opened and closed on one thread.
		let mut sink = super::Sink::open(self).await?;

		let rendition = self.probe_sink(&mut sink, frame).await?;
		Ok((rendition, sink))
	}

	async fn probe_sink(&self, sink: &mut super::Sink, frame: Frame) -> Result<hang::catalog::VideoConfig, Error> {
		// No cut: the first picture out of a fresh encoder is a keyframe on every backend, which
		// is what carries the parameter sets, and a backend that cannot cut still probes.
		sink.encode(frame).await?;
		let mut bitstream = Vec::new();
		while let Some(encoded) = sink.receive()? {
			bitstream.extend_from_slice(&encoded.payload);
		}
		// A backend that pipelines holds the first frame, so drain it rather than reading nothing.
		if bitstream.is_empty() {
			sink.flush().await?;
			while let Some(encoded) = sink.receive()? {
				bitstream.extend_from_slice(&encoded.payload);
			}
		}

		self.probed_rendition(sink, &bitstream)
	}

	fn probed_rendition(&self, sink: &super::Sink, bitstream: &[u8]) -> Result<hang::catalog::VideoConfig, Error> {
		let parsed = match self.codec {
			Codec::H264 => moq_mux::codec::h264::config(bitstream),
			Codec::H265 => moq_mux::codec::h265::config(bitstream),
			Codec::Av1 => moq_mux::codec::av1::config(bitstream),
		};
		let mut rendition = parsed.map_err(|err| {
			Error::codec(anyhow::anyhow!(
				"{} emitted no usable parameter sets: {err}",
				sink.name()
			))
		})?;

		// The target bitrate is nowhere in the bitstream, whose HRD only bounds the decoder's buffer, and
		// the framerate only rides in an optional VUI. Fill them from the config that produced the rest.
		rendition.bitrate = Some(self.resolved_bitrate().as_bps());
		rendition.framerate.get_or_insert(self.framerate.as_f64());
		rendition.reorder = sink.applied().reorder(rendition.reorder);
		rendition.delay = sink.applied().delay();
		Ok(rendition)
	}

	/// The color space backends request in the VUI and expect on input frames.
	pub(crate) fn resolved_color(&self) -> Color {
		self.color.unwrap_or_else(|| Color::infer(self.size()))
	}

	/// The resize options, scaling on this encoder's device unless they name one.
	fn resolved_resize(&self) -> Option<crate::resize::Config> {
		let mut resize = self.resize.clone()?;
		if resize.device == Device::Auto {
			resize.device = self.device.clone();
		}
		Some(resize)
	}

	/// The rendition's cap: [`bitrate`](Self::bitrate), or the default for its size, frame rate, and
	/// codec.
	///
	/// The default is `7.2 Mbps x Mpx / (1 + Mpx / 1.38)`, which levels off toward 10 Mbps, for
	/// H.264 at 30 fps: 720p30 is 4 Mbps and 1080p30 is 6 Mbps. Frame rate scales it by
	/// `(30 + (fps - 30) / 2) / 30`, since delta frames make it less than linear, and the codec by
	/// its efficiency against H.264 (H.265 is 0.7, AV1 0.6): [`hang::catalog::typical_bitrate`], which the JS
	/// publisher derives too.
	pub fn resolved_bitrate(&self) -> moq_net::bandwidth::Rate {
		self.bitrate
			.unwrap_or_else(|| default_bitrate(self.size(), self.framerate, self.codec))
	}
}

/// The cap an unconfigured encode resolves to; see [`Config::resolved_bitrate`].
pub(crate) fn default_bitrate(size: Size, framerate: FrameRate, codec: Codec) -> moq_net::bandwidth::Rate {
	let kind = match codec {
		Codec::H264 => hang::catalog::VideoCodecKind::H264,
		Codec::H265 => hang::catalog::VideoCodecKind::H265,
		Codec::Av1 => hang::catalog::VideoCodecKind::AV1,
	};
	moq_net::bandwidth::Rate::from_bps(hang::catalog::typical_bitrate(size.pixels(), framerate.as_f64(), kind))
}

/// Video encoder. Build one with [`Encoder::new`], submit raw [`Frame`]s via
/// [`encode`](Self::encode), [`receive`](Self::receive) the resulting
/// [`Encoded`] access units until it returns `None`, and publish them through a
/// [`Publisher`](super::Publisher) built for the same [`Codec`].
///
/// An encoder is bound to the thread that opens it. Use [`Sink`](super::Sink)
/// when the owner can move between threads.
///
/// ```compile_fail
/// fn move_to_another_thread(encoder: moq_video::encode::Encoder) {
///     std::thread::spawn(move || drop(encoder));
/// }
/// ```
pub struct Encoder {
	backend: Box<dyn backend::Backend>,
	codec: Codec,
	size: Size,
	bitrate: moq_net::bandwidth::Rate,
	/// What the backend wrote into the bitstream's VUI, kept so a frame declaring
	/// a different space is caught rather than silently mislabeled.
	color: Color,
	/// A cut asked for by [`Encoder::cut`], applied to the next frame. Held
	/// rather than applied immediately because the caller decides a group
	/// boundary before it has the frame that opens it.
	pending_cut: bool,
	/// How to rehearse the first frame, until it is in; see
	/// [`Backend::rehearsal`](backend::Backend::rehearsal).
	rehearsal: Option<u32>,
	/// Where [`Config::join`] cuts a source slower than its frame rate.
	join: Join,
	/// How to scale a frame at another size, if at all; see [`Config::resize`].
	resize: Option<crate::resize::Config>,
	#[cfg(target_os = "linux")]
	input: Option<crate::frame::vulkan::Device>,
	/// Keeps direct use bound to the constructing thread, regardless of backend.
	_thread_bound: PhantomData<Rc<()>>,
}

impl Encoder {
	/// Open an encoder for `config`.
	///
	/// On Windows, the Media Foundation backend requires this thread to enter
	/// the COM multithreaded apartment. From a single-threaded apartment, use
	/// [`Sink::open`](super::Sink::open) to run the codec on its own thread.
	pub fn new(config: &Config) -> Result<Self, Error> {
		// I420 chroma is subsampled 2x2, so the encoded resolution must be even.
		let size = config.size();
		size.validate("encoder")?;
		size.validate_encodable("encoder", config.framerate)?;
		if config.join.is_zero() {
			return Err(Error::ZeroJoin);
		}
		config.qp.validate()?;

		let backend = backend::open(config)?;
		let applied = backend.applied();
		tracing::debug!(encoder = backend.name(), requested = ?config.preset, applied = ?applied.preset, frame_drops = ?applied.frame_drops, controls = %applied.controls, "encoder preset");
		Ok(Self {
			size: backend.size().unwrap_or(size),
			rehearsal: backend.rehearsal(),
			backend,
			codec: config.codec,
			bitrate: config.resolved_bitrate(),
			color: config.resolved_color(),
			pending_cut: false,
			join: Join::new(config),
			resize: config.resolved_resize(),
			#[cfg(target_os = "linux")]
			input: config.input,
			_thread_bound: PhantomData,
		})
	}

	/// The encoder name in use, e.g. `"videotoolbox"`.
	pub fn name(&self) -> &str {
		self.backend.name()
	}

	/// The latency and compression controls the backend applied for
	/// [`Config::preset`], and whether it cuts, fixed for the session's lifetime.
	pub fn applied(&self) -> Applied {
		Applied {
			cut: self.backend.can_cut(),
			..self.backend.applied()
		}
	}

	#[cfg(all(target_os = "linux", feature = "vulkan-video"))]
	pub(crate) fn parameter_sets(&self) -> Option<bytes::Bytes> {
		self.backend.parameter_sets()
	}

	/// The resolution this encoder emits; external Vulkan inputs may be larger.
	pub fn size(&self) -> Size {
		self.size
	}

	/// The current target bitrate: what [`Config::bitrate`] resolved to at open, or
	/// the last value [`set_bitrate`](Self::set_bitrate) accepted.
	pub fn bitrate(&self) -> moq_net::bandwidth::Rate {
		self.bitrate
	}

	/// Retune the live encoder to `bitrate`, taking effect from roughly the next frame. No IDR is forced, so this is cheap enough to
	/// drive from a congestion controller: pair it with
	/// [`moq_mux::rate::Control`], which decides *when* the target
	/// is worth moving.
	///
	/// Setting the rate the encoder is already at does nothing and succeeds.
	///
	/// # Errors
	///
	/// Returns [`Error::BitrateUnsupported`] if this backend can't retune while
	/// running. That's not fatal: the encoder keeps running at its current rate,
	/// so a caller driving a control loop keeps encoding, and may try again later.
	pub fn set_bitrate(&mut self, bitrate: moq_net::bandwidth::Rate) -> Result<(), Error> {
		if bitrate == self.bitrate {
			return Ok(());
		}
		// The backends speak to codec APIs that want a plain integer, so the unit is
		// unwrapped once here rather than in each of them.
		self.backend.set_bitrate(bitrate.as_bps())?;
		// Only after the backend accepts it, so a failed set doesn't leave the
		// getter reporting a rate the encoder isn't using.
		self.bitrate = bitrate;
		Ok(())
	}

	/// The codec this encoder emits. A [`Publisher`](super::Publisher) must be
	/// built for the same codec to publish its packets.
	pub fn codec(&self) -> Codec {
		self.codec
	}

	/// Cut a new group at the next frame, on top of the boundaries
	/// [`Config::join`] places on its own. Today that means encoding it as a
	/// keyframe (an IDR), so a subscriber can start decoding there.
	///
	/// Rarely needed: the encoder opens groups automatically, so reach for this
	/// only when something outside the encoder needs a boundary at a specific
	/// frame. A source group boundary (transcode mirrors the source's groups) is
	/// the usual reason; a scene change, a source switch, or a subscriber joining
	/// over [`track::Info::refresh`](moq_net::track::Info::refresh) are others.
	/// Capture cuts for joiners itself.
	///
	/// The request waits for the next [`encode`](Self::encode) rather than applying
	/// at once, so it is safe to call before the frame exists. Calling it repeatedly
	/// before a frame arrives cuts once, not several times.
	///
	/// # Errors
	///
	/// Returns [`Error::CutUnsupported`] when this backend cannot force a group
	/// boundary (a V4L2 driver without the force-keyframe control), in which case
	/// nothing is queued: groups keep falling every [`Config::join`]'s worth of
	/// frames at [`Config::framerate`], and the caller decides whether that layout
	/// is acceptable rather than finding out from the stream.
	pub fn cut(&mut self) -> Result<(), Error> {
		self.check_cut()?;
		self.pending_cut = true;
		Ok(())
	}

	/// What [`cut`](Self::cut) would answer, without queueing anything.
	pub(crate) fn check_cut(&self) -> Result<(), Error> {
		match self.backend.can_cut() {
			true => Ok(()),
			false => Err(Error::CutUnsupported(self.backend.name())),
		}
	}

	/// Submit one raw [`Frame`], whether it came from capture, a decoder (the
	/// transcode input path), or your own pixels via
	/// [`Surface::rgba`](crate::Surface::rgba).
	///
	/// Its access units come out of [`receive`](Self::receive), each carrying the
	/// timestamp of the raw frame it came from: a backend that buffers readies an
	/// earlier frame's output, so the two don't always line up.
	///
	/// A GPU surface feeds a hardware encoder on the same device directly
	/// (NVDEC -> NVENC never leaves the GPU, a `CVPixelBuffer` goes straight to
	/// VideoToolbox); anything else falls back to a CPU I420 upload. The frame must
	/// already be at the encoder's resolution, except external Vulkan inputs
	/// which the backend scales on the GPU. [`Config::resize`] scales the rest
	/// here; without it, scale them with
	/// [`Frame::resize`](crate::Frame::resize), which
	/// [`decode::Config::scale_hint`](crate::decode::Config::scale_hint) lets a
	/// hardware decoder make a no-op. An [unscaled](moq_net::Timestamp::unscaled)
	/// frame has no time and fails with [`Error::TimeOverflow`].
	pub fn encode(&mut self, frame: &Frame) -> Result<(), Error> {
		// A transposed frame is why this compares the shape rather than a byte
		// count: 240x320 and 320x240 hold the same number of bytes.
		#[cfg(target_os = "linux")]
		let external = if let crate::Surface::Vulkan(image) = &frame.surface {
			let device = image.image().device;
			if self.input != Some(device) {
				return Err(Error::Unsupported(format!(
					"external Vulkan {device} does not match encoder input {:?}",
					self.input
				)));
			}
			true
		} else {
			false
		};
		#[cfg(not(target_os = "linux"))]
		let external = false;
		// A backend that scales a GPU surface itself writes it straight into its
		// own input, rather than into a scaled copy made here.
		let scaled = external
			|| self.resize.as_ref().is_some_and(|config| {
				config.output.resolve(&frame.surface) == crate::Output::Native && self.backend.scales(&frame.surface)
			});
		let resized;
		let frame = match &self.resize {
			Some(config) if !scaled && frame.size() != self.size => {
				resized = frame.resize(self.size, config)?;
				&resized
			}
			_ => frame,
		};
		let size = frame.size();
		if !scaled && size != self.size {
			return Err(Error::codec(anyhow::anyhow!(
				"frame {size} does not match encoder {}",
				self.size
			)));
		}
		// The VUI is fixed when the session opens, so a frame in a different space
		// would be encoded under the wrong label. Reached by resizing across the
		// standard-definition boundary, where the pixels keep their space but the
		// encoder was sized into another one, and by a source whose space changes
		// mid-stream.
		// A frame the backend scales keeps its samples' space, and an unlabelled
		// one means what `Color::infer` guesses for its own size, as
		// `Frame::resize` would have labelled the copy.
		let color = match frame.surface.color() {
			None if scaled && !external && size != self.size => Some(Color::infer(size)),
			color => color,
		};
		if let Some(color) = color
			&& color != self.color
		{
			return Err(Error::ColorMismatch {
				frame: color,
				encoder: self.color,
			});
		}
		// Video is timed: an unscaled frame has no time to space keyframes by.
		let timestamp = std::time::Duration::try_from(frame.timestamp)?;
		let cut = self.pending_cut || (self.backend.can_cut() && self.join.due(timestamp));
		if let Some(flat) = self.rehearsal {
			self.rehearse(frame, flat)?;
		}
		// A rehearsed picture is coded again as the keyframe it already was.
		self.backend.encode(frame, cut || self.rehearsal.is_some())?;
		self.rehearsal = None;
		// Cleared only once the frame is through: a failed encode produced no
		// picture, so the request still belongs to whatever comes next rather than
		// being swallowed. The size check above returns early for the same reason.
		self.pending_cut = false;
		self.join.encoded(timestamp, cut);
		Ok(())
	}

	/// Code the first picture, then `flat` flat ones, and discard them all.
	fn rehearse(&mut self, frame: &Frame, flat: u32) -> Result<(), Error> {
		// Discarded one by one, so a failure leaves none of them for the caller to receive.
		let mut discard = |frame: &Frame, cut| {
			self.backend.encode(frame, cut)?;
			while self.backend.receive()?.is_some() {}
			Ok::<_, Error>(())
		};
		discard(frame, true)?;
		let gray = I420::new(self.size, vec![128; I420::len(self.size)?])?;
		let gray = Frame::new(frame.timestamp, Surface::I420(gray));
		for _ in 0..flat {
			discard(&gray, false)?;
		}
		Ok(())
	}

	/// Pop the oldest ready access unit, or `None` while the codec holds the rest.
	///
	/// Call until it returns `None` after each [`encode`](Self::encode) and
	/// [`flush`](Self::flush).
	pub fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		let encoded = self.backend.receive()?;
		if let Some(encoded) = &encoded {
			self.join.observe(encoded);
		}
		Ok(encoded)
	}

	/// Mark the end of input, so [`receive`](Self::receive) returns every access
	/// unit the codec is still holding. The encoder stays ready for the frames
	/// that follow. Each keeps the timestamp of the raw frame it was encoded from,
	/// so a drained tail stays in step with what came before it.
	///
	/// Call it before dropping the encoder, or its last frames are lost.
	///
	/// Reach for this at a boundary the output has to respect, which for a live
	/// broadcast is a group: a hardware codec that pipelines holds the last frames
	/// of a group past its end, and they would otherwise be published into the next
	/// group ahead of its keyframe, where a consumer joining there cannot decode
	/// them. Publishing frame-by-frame with no group structure needs none of this.
	///
	/// Not free: emptying the pipeline gives up the overlap between one frame's
	/// encode and the next frame's submission, so flush at boundaries rather than
	/// per frame.
	pub fn flush(&mut self) -> Result<(), Error> {
		self.backend.flush()
	}

	/// Submit `frame` and collect everything it readied.
	#[cfg(test)]
	pub(crate) fn encode_all(&mut self, frame: &Frame) -> Result<Vec<Encoded>, Error> {
		self.encode(frame)?;
		self.receive_all()
	}

	/// Flush and collect the tail.
	#[cfg(test)]
	pub(crate) fn flush_all(&mut self) -> Result<Vec<Encoded>, Error> {
		self.flush()?;
		self.receive_all()
	}

	#[cfg(test)]
	fn receive_all(&mut self) -> Result<Vec<Encoded>, Error> {
		let mut encoded = Vec::new();
		while let Some(unit) = self.receive()? {
			encoded.push(unit);
		}
		Ok(encoded)
	}
}

/// The keyframes [`Config::join`] adds for a source slower than [`Config::framerate`].
///
/// Each backend keys every [`Config::keyframe_interval`] frames, which a slower
/// source (a camera dropping to 20 fps in low light) stretches past the join the
/// catalog declared. This keys the first frame whose distance from the last
/// keyframe, counted in frames at the configured rate and rounded to the nearest,
/// reaches that interval: a source at the configured rate keys on the same frame
/// as the backend whatever its jitter, and a slower one overshoots the join by
/// less than one of its frames. A faster source reaches the backend's count first.
struct Join {
	framerate: FrameRate,
	interval: u32,
	/// The last keyframe's timestamp, `None` before the first frame, which every
	/// backend keys.
	last: Option<std::time::Duration>,
}

impl Join {
	fn new(config: &Config) -> Self {
		Self {
			framerate: config.framerate,
			interval: config.keyframe_interval(),
			last: None,
		}
	}

	/// Whether the frame at `timestamp` is due a keyframe.
	fn due(&self, timestamp: std::time::Duration) -> bool {
		self.last
			.and_then(|last| timestamp.checked_sub(last))
			.is_some_and(|elapsed| self.framerate.frames(elapsed) >= self.interval)
	}

	/// The frame at `timestamp` went in, keyed when `cut`.
	fn encoded(&mut self, timestamp: std::time::Duration, cut: bool) {
		// A timestamp behind the last keyframe starts a new timeline, measured from
		// here rather than held until it catches up with the old one.
		if cut || self.last.is_none_or(|last| timestamp < last) {
			self.last = Some(timestamp);
		}
	}

	/// Count `encoded` if it is a keyframe, including one the backend placed on
	/// its own count, so the next is measured from the latest.
	fn observe(&mut self, encoded: &Encoded) {
		if encoded.keyframe {
			self.last = self.last.max(std::time::Duration::try_from(encoded.timestamp).ok());
		}
	}
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod external_tests {
	use super::*;
	use crate::encode::backend::probe;
	use crate::frame::vulkan::{Device, Format, Handles, Image, Memory};
	use std::os::unix::net::UnixStream;

	fn device() -> Device {
		Device {
			device_uuid: [0xaa; 16],
			driver_uuid: [0xbb; 16],
			render_node: None,
		}
	}

	#[tokio::test]
	async fn unknown_external_device_is_refused_at_open_and_probe() {
		let mut config = Config::new(320, 240, FrameRate::new(30, 1).unwrap());
		config.input = Some(device());
		let error = match Encoder::new(&config) {
			Ok(_) => panic!("opened an unrelated device"),
			Err(error) => error,
		};
		assert!(error.to_string().contains(&device().to_string()), "{error}");
		let error = config.probe().await.unwrap_err();
		assert!(error.to_string().contains(&device().to_string()), "{error}");
		config.backend = Backend::Software;
		assert!(matches!(Encoder::new(&config), Err(Error::NoEncoder(_))));
	}

	#[test]
	fn refuses_external_frame_on_an_encoder_without_that_device() {
		let probe = probe::Scope::new();
		let config = {
			let mut config = Config::new(320, 240, FrameRate::new(30, 1).unwrap());
			config.backend = probe.backend(probe::NAME);
			config
		};
		let mut encoder = Encoder::new(&config).unwrap();
		let (memory, timeline) = UnixStream::pair().unwrap();
		// No Vulkan import is attempted: the encoder rejects the device first.
		let (image, _) = crate::frame::vulkan::mock_frame(
			Handles {
				memory: memory.into(),
				timeline: timeline.into(),
			},
			Image {
				device: device(),
				memory: Memory::OpaqueFd { memory_type: 0 },
				size: config.size(),
				allocation_size: 4096,
				format: Format::Rgba8,
			},
		);
		let frame = Frame::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			crate::Surface::Vulkan(image),
		);
		let error = encoder.encode_all(&frame).unwrap_err();
		assert!(error.to_string().contains(&device().to_string()), "{error}");
		assert!(frame.surface.to_i420().is_err());
	}
}

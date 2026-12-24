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
	/// (VA-API on Linux).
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
///   driver, which may clamp them to its range.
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
	/// The color space of the input frames, requested in the bitstream's VUI so a
	/// decoder doesn't have to guess. Media Foundation drivers may omit it, leaving
	/// the decoder to infer the space from the picture size. `None` uses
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
mod tests {
	#![cfg_attr(
		not(feature = "openh264"),
		expect(dead_code, reason = "only the `openh264` feature uses it")
	)]

	use std::collections::VecDeque;

	use super::*;

	use crate::{I420, Surface};

	#[test]
	fn codec_names_round_trip() {
		for codec in [Codec::H264, Codec::H265, Codec::Av1] {
			assert_eq!(codec.to_string().parse::<Codec>().unwrap(), codec);
		}
		assert!(matches!("vp9".parse::<Codec>(), Err(Error::UnsupportedConfig(_))));
	}

	/// The rate an encoder writes for its decoder's buffer is not the target it was asked for.
	#[test]
	fn a_probe_declares_the_configured_bitrate() {
		let _probe = crate::encode::backend::probe::exclusive();
		let mut config = Config::new(64, 64, crate::FrameRate::new(25, 1).unwrap());
		config.codec = Codec::H264;
		config.backend = Backend::Named(crate::encode::backend::probe::NAME.into());
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(5_000_000));
		let sink = pollster::block_on(super::super::Sink::open(&config)).unwrap();
		// x264's `nal-hrd=cbr:bitrate=9000`.
		let annexb = [
			0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1e, 0xac, 0xe4, 0x10, 0x9b, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
			0x00, 0x03, 0x03, 0x2e, 0x04, 0x00, 0x00, 0x89, 0x54, 0x40, 0x00, 0x11, 0x2a, 0x8e, 0x4c, 0x30, 0x07, 0x8b,
			0x16, 0x89, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
		];
		let declared = moq_mux::codec::h264::config(&annexb).unwrap().bitrate;
		assert!(declared.is_some_and(|declared| declared > 5_000_000));
		assert_eq!(
			config.probed_rendition(&sink, &annexb).unwrap().bitrate,
			Some(5_000_000)
		);
	}

	#[test]
	fn reorder_is_declared_only_for_confirmed_controls() {
		for preset in [Preset::LowLatency, Preset::Balanced, Preset::Quality] {
			let applied = Applied {
				preset: Some(preset),
				..Applied::default()
			};
			assert_eq!(applied.reorder(None), Some(0));
			assert_eq!(applied.reorder(Some(3)), Some(0));
		}
		let unconfirmed = Applied::default();
		assert_eq!(unconfirmed.reorder(None), None);
		assert_eq!(unconfirmed.reorder(Some(3)), Some(3));
	}

	#[test]
	fn delay_is_a_known_zero_only_for_confirmed_controls() {
		for preset in [Preset::LowLatency, Preset::Balanced, Preset::Quality] {
			let applied = Applied {
				preset: Some(preset),
				..Applied::default()
			};
			assert_eq!(applied.delay(), Some(std::time::Duration::ZERO));
		}
		assert_eq!(Applied::default().delay(), None);
	}

	/// A mid-gray RGBA buffer: encodable without a camera.
	fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
		vec![0x80u8; width as usize * height as usize * 4]
	}

	/// The `index`th frame of a mid-gray 30fps stream, so a round-tripped
	/// timestamp identifies the frame it came from.
	fn gray_frame(width: u32, height: u32, index: u64) -> Frame {
		let surface = Surface::rgba(&gray_rgba(width, height), Size::new(width, height)).unwrap();
		Frame::new(at(index), surface)
	}

	/// The presentation time of frame `index` at 30fps.
	fn at(index: u64) -> moq_net::Timestamp {
		moq_net::Timestamp::from_micros(index * 33_333).unwrap()
	}

	/// The payloads of some encoded frames, for the Annex-B assertions.
	fn payloads(frames: &[Encoded]) -> Vec<bytes::Bytes> {
		frames.iter().map(|f| f.payload.clone()).collect()
	}

	#[test]
	#[cfg(feature = "openh264")]
	fn software_encoder_emits_annexb() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).expect("openh264 is vendored, always available");
		assert_eq!(encoder.name(), "openh264");

		let mut frames = Vec::new();
		for i in 0..30 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			frames.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty(), "encoder produced no packets");

		// Every encoded frame carries the timestamp of the raw frame it came from,
		// so the stream stays in step even if a backend buffers.
		let micros: Vec<u128> = frames.iter().map(|f| f.timestamp.as_micros().unwrap()).collect();
		assert!(
			micros.windows(2).all(|w| w[0] < w[1]),
			"encoded timestamps not strictly increasing: {micros:?}"
		);
		assert!(
			micros.iter().all(|&t| t % 33_333 == 0 && t < 30 * 33_333),
			"encoded timestamp outside the fed set: {micros:?}"
		);

		// The first packet must start with an Annex-B start code so the Annex-B
		// importer can find the inline SPS/PPS.
		let packets = payloads(&frames);
		let first = &packets[0];
		let has_start_code = first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]);
		assert!(
			has_start_code,
			"first packet is not Annex-B: {:02x?}",
			&first[..first.len().min(8)]
		);
	}

	/// The same path starting from planar I420 the caller already has.
	#[test]
	#[cfg(feature = "openh264")]
	fn encode_i420_surface_emits_annexb() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		// A mid-gray I420 frame: flat 0x80 across all three planes.
		let size = Size::new(320, 240);
		let i420 = I420::new(size, vec![0x80u8; I420::len(size).unwrap()]).unwrap();
		let frame = Frame::new(at(0), Surface::I420(i420));
		let mut frames = encoder.encode_all(&frame).unwrap();
		frames.extend(encoder.flush_all().unwrap());
		assert!(!frames.is_empty());
		let packets = payloads(&frames);
		assert!(packets[0].starts_with(&[0, 0, 0, 1]) || packets[0].starts_with(&[0, 0, 1]));
	}

	/// A frame that isn't the encoder's size must error rather than encode its
	/// top-left corner.
	#[test]
	fn encode_rejects_dimension_mismatch() {
		let Ok(mut encoder) = Encoder::new(&Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())) else {
			return;
		};
		assert!(matches!(
			encoder.encode_all(&gray_frame(640, 480, 0)),
			Err(Error::Codec(_))
		));
	}

	/// An encoder told to resize scales a frame at another size itself, so a
	/// [`Sink`](super::super::Sink) does that work on its own thread.
	#[test]
	fn encode_resizes_when_configured() {
		let mut config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		config.resize = Some(crate::resize::Config::default());
		let Ok(mut encoder) = Encoder::new(&config) else {
			return;
		};
		let mut frames = encoder.encode_all(&gray_frame(640, 480, 0)).unwrap();
		frames.extend(encoder.flush_all().unwrap());
		assert!(!frames.is_empty());
	}

	/// A transposed frame is why the encoder compares the shape rather than the
	/// byte count: 240x320 and 320x240 hold the same number of bytes, so a length
	/// check alone would accept this and encode garbage.
	#[test]
	fn encode_rejects_transposed_frame() {
		let Ok(mut encoder) = Encoder::new(&Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())) else {
			return;
		};

		let transposed = gray_frame(240, 320, 0);
		assert_eq!(
			gray_rgba(240, 320).len(),
			gray_rgba(320, 240).len(),
			"the byte counts must collide"
		);
		assert!(matches!(encoder.encode_all(&transposed), Err(Error::Codec(_))));
	}

	#[test]
	fn unknown_named_encoder_errors() {
		let config = Config {
			backend: Backend::Named("definitely_not_a_codec".into()),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		// Not `NoEncoder`: that reads "no usable video encoder found (tried: )"
		// and describes a machine with no encoder rather than a name that is not
		// one. The name asked for and the names available are both here.
		let err = Encoder::new(&config).err().expect("an unknown name cannot open");
		assert!(
			matches!(&err, Error::UnknownEncoder { name, .. } if name == "definitely_not_a_codec"),
			"unexpected error: {err:?}",
		);
	}

	/// Exercises the hand-rolled VideoToolbox backend end to end on macOS:
	/// synthetic frames through the real `VTCompressionSession`, asserting the
	/// AVCC -> Annex-B conversion produces a self-contained IDR (SPS+PPS+slice).
	#[cfg(apple)]
	#[test]
	fn videotoolbox_emits_annexb_keyframe() {
		let config = Config {
			backend: Backend::Named("videotoolbox".into()),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).expect("videotoolbox is available on macOS");
		assert_eq!(encoder.name(), "videotoolbox");

		let mut frames = Vec::new();
		for i in 0..10 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			frames.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty(), "encoder produced no packets");
		// VideoToolbox completes each frame before returning, so the timestamps come
		// back one per input frame, in order.
		let micros: Vec<u128> = frames.iter().map(|f| f.timestamp.as_micros().unwrap()).collect();
		assert!(
			micros.windows(2).all(|w| w[0] < w[1]),
			"encoded timestamps not strictly increasing: {micros:?}"
		);

		let packets = payloads(&frames);
		let first = &packets[0];
		assert!(
			first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]),
			"first packet is not Annex-B"
		);

		// The first access unit must be a self-contained IDR: SPS (7), PPS (8),
		// IDR slice (5), all spliced in-band by the AVCC -> Annex-B conversion.
		let types = nal_types(first);
		assert!(types.contains(&7), "no SPS in first packet: {types:?}");
		assert!(types.contains(&8), "no PPS in first packet: {types:?}");
		assert!(types.contains(&5), "first packet is not an IDR: {types:?}");
	}

	/// HEVC via VideoToolbox: synthetic frames through the real
	/// `VTCompressionSession` with `kCMVideoCodecType_HEVC`, asserting the
	/// HVCC -> Annex-B conversion produces a self-contained IRAP (VPS+SPS+PPS+IDR).
	#[cfg(apple)]
	#[test]
	fn videotoolbox_emits_annexb_keyframe_h265() {
		let config = Config {
			codec: Codec::H265,
			backend: Backend::Named("videotoolbox".into()),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).expect("videotoolbox HEVC is available on macOS");
		assert_eq!(encoder.name(), "videotoolbox");
		assert_eq!(encoder.codec(), Codec::H265);

		let mut frames = Vec::new();
		for i in 0..10 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			frames.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty(), "encoder produced no packets");
		let packets = payloads(&frames);
		let first = &packets[0];
		assert!(
			first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]),
			"first packet is not Annex-B"
		);

		// The first access unit must be a self-contained IRAP: VPS (32), SPS (33),
		// PPS (34), and an IDR slice (16..=23), spliced in-band by the conversion.
		let types = hevc_nal_types(first);
		assert!(types.contains(&32), "no VPS in first packet: {types:?}");
		assert!(types.contains(&33), "no SPS in first packet: {types:?}");
		assert!(types.contains(&34), "no PPS in first packet: {types:?}");
		assert!(
			types.iter().any(|t| (16..=23).contains(t)),
			"first packet is not an IRAP: {types:?}"
		);
	}

	/// HEVC NAL unit types in an Annex-B buffer (type = `(byte >> 1) & 0x3f`).
	#[cfg(apple)]
	fn hevc_nal_types(annexb: &[u8]) -> Vec<u8> {
		let mut types = Vec::new();
		let mut i = 0;
		while i + 3 < annexb.len() {
			if annexb[i..i + 3] == [0, 0, 1] {
				types.push((annexb[i + 3] >> 1) & 0x3f);
				i += 3;
			} else {
				i += 1;
			}
		}
		types
	}

	/// Feed a GPU surface (NV12 `CVPixelBuffer`) straight into VideoToolbox:
	/// the zero-copy capture -> encode path, no I420 round-trip.
	#[cfg(apple)]
	#[test]
	fn videotoolbox_encodes_surface_zero_copy() {
		let config = Config {
			backend: Backend::Named("videotoolbox".into()),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		let mut frames = Vec::new();
		for i in 0..10 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			let frame = Frame::new(at(i), Surface::PixelBuffer(nv12_surface(320, 240)));
			frames.extend(encoder.encode_all(&frame).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty());
		let packets = payloads(&frames);
		let types = nal_types(&packets[0]);
		assert!(
			types.contains(&7) && types.contains(&8) && types.contains(&5),
			"no IDR: {types:?}"
		);
	}

	/// A software encoder must download a GPU surface to I420 first. Exercises
	/// the NV12 -> I420 fallback path.
	#[cfg(all(apple, feature = "openh264"))]
	#[test]
	fn openh264_downloads_surface() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		encoder.cut().unwrap();
		let frame = Frame::new(at(0), Surface::PixelBuffer(nv12_surface(320, 240)));
		let mut frames = encoder.encode_all(&frame).unwrap();
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty());
		let packets = payloads(&frames);
		assert!(packets[0].starts_with(&[0, 0, 0, 1]) || packets[0].starts_with(&[0, 0, 1]));
	}

	/// A mid-gray NV12 `CVPixelBuffer`, the format AVFoundation/ScreenCaptureKit
	/// hand us. Y and interleaved UV planes filled with 128.
	#[cfg(apple)]
	fn nv12_surface(width: u32, height: u32) -> crate::frame::apple::PixelBuffer {
		use std::ptr::{self, NonNull};

		use objc2_core_foundation::CFRetained;
		use objc2_core_video::{
			CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
			CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
			kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
		};

		let mut raw: *mut CVPixelBuffer = ptr::null_mut();
		let status = unsafe {
			CVPixelBufferCreate(
				None,
				width as usize,
				height as usize,
				kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
				None,
				NonNull::new(&mut raw).unwrap(),
			)
		};
		assert_eq!(status, 0, "CVPixelBufferCreate failed");
		let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };

		let flags = CVPixelBufferLockFlags(0);
		assert_eq!(unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) }, 0);
		for (plane, rows) in [(0usize, height as usize), (1usize, height as usize / 2)] {
			let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane) as *mut u8;
			let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
			unsafe { ptr::write_bytes(base, 128, stride * rows) };
		}
		unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };

		crate::frame::apple::PixelBuffer::new(buffer, width, height)
	}

	/// NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
	/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
	fn nal_types(annexb: &[u8]) -> Vec<u8> {
		let mut types = Vec::new();
		let mut i = 0;
		while i + 3 < annexb.len() {
			if annexb[i..i + 3] == [0, 0, 1] {
				types.push(annexb[i + 3] & 0x1f);
				i += 3;
			} else {
				i += 1;
			}
		}
		types
	}

	/// CPU path: synthetic RGBA through the Media Foundation hardware encoder
	/// (I420 -> system-memory NV12 upload). Ignored: needs a hardware encoder MFT,
	/// which GPU-less CI runners lack. Run with `--ignored`.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "needs a Media Foundation hardware encoder; see quest/parked/video-hardware.md"]
	fn mediafoundation_cpu_rgba() {
		let config = Config {
			backend: Backend::Named("mediafoundation".into()),
			..Config::new(640, 480, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).expect("hardware H.264 encoder available");
		assert_eq!(encoder.name(), "mediafoundation");

		let mut frames = Vec::new();
		for i in 0..30 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			frames.extend(encoder.encode_all(&gray_frame(640, 480, i)).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		assert!(!frames.is_empty(), "encoder produced no packets");
		// The MFT buffers, so packets come back stamped with the frame they were
		// encoded from rather than whichever frame was going in at the time.
		let micros: Vec<u128> = frames.iter().map(|f| f.timestamp.as_micros().unwrap()).collect();
		assert!(
			micros.windows(2).all(|w| w[0] < w[1]),
			"encoded timestamps not strictly increasing: {micros:?}"
		);
		assert!(
			micros.iter().all(|&t| t % 33_333 == 0 && t < 30 * 33_333),
			"encoded timestamp outside the fed set: {micros:?}"
		);

		let packets = payloads(&frames);
		let types = nal_types(&packets[0]);
		assert!(types.contains(&7), "no SPS in first packet: {types:?}");
		assert!(types.contains(&8), "no PPS in first packet: {types:?}");
		assert!(types.contains(&5), "first packet is not an IDR: {types:?}");
	}

	/// Full zero-copy path: real camera -> D3D11 NV12 texture -> hardware encoder
	/// via the DXGI device manager, no CPU round-trip. Ignored: needs a camera and
	/// a GPU. Run with `--ignored`.
	#[cfg(all(target_os = "windows", feature = "capture"))]
	#[tokio::test]
	#[ignore = "needs a Windows camera and GPU; see quest/parked/video-hardware.md"]
	async fn mediafoundation_camera_texture() {
		let mut camera = crate::capture::open(&crate::capture::Config::default())
			.await
			.expect("open default camera");
		let (w, h) = (camera.width(), camera.height());

		let config = Config {
			backend: Backend::Named("mediafoundation".into()),
			..Config::new(w, h, camera.framerate().unwrap_or(crate::FrameRate::integer(30)))
		};
		let mut encoder = Encoder::new(&config).expect("hardware H.264 encoder available");

		let mut frames = Vec::new();
		let mut textures = 0;
		for i in 0..30 {
			let frame = camera
				.read()
				.await
				.expect("read camera frame")
				.expect("frame, not end of stream");
			if matches!(frame.surface, Surface::Texture(_)) {
				textures += 1;
			}
			if i == 0 {
				encoder.cut().unwrap();
			}
			frames.extend(encoder.encode_all(&frame).unwrap());
		}
		frames.extend(encoder.flush_all().unwrap());

		// On a GPU this exercises the zero-copy texture path; the assert guards
		// against silently testing only the CPU fallback.
		assert!(textures > 0, "capture never produced a GPU texture");
		assert!(!frames.is_empty(), "encoder produced no packets");
		let packets = payloads(&frames);
		let types = nal_types(&packets[0]);
		assert!(
			types.contains(&7) && types.contains(&8) && types.contains(&5),
			"no IDR: {types:?}"
		);
	}

	/// The openh264 retune goes through the raw `set_option` FFI, so this covers
	/// both that the call is accepted and that the encoder keeps producing after
	/// it. A wrong option id or a bad `SBitrateInfo` layout would fail here.
	#[test]
	#[cfg(feature = "openh264")]
	fn set_bitrate_retunes_software_encoder() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		let opened = encoder.bitrate();
		assert_eq!(opened, config.resolved_bitrate());

		// Encode first: this is the live-retune path, once the encoder exists.
		encoder.encode_all(&gray_frame(320, 240, 0)).unwrap();

		let halved = opened.scaled(0.5);
		encoder.set_bitrate(halved).unwrap();
		assert_eq!(encoder.bitrate(), halved);

		// The retuned encoder must still emit a decodable keyframe, not wedge.
		let frames = encoder.encode_all(&gray_frame(320, 240, 1)).unwrap();
		assert!(!frames.is_empty(), "encoder produced nothing after a retune");
		let packets = payloads(&frames);
		assert!(packets[0].starts_with(&[0, 0, 0, 1]) || packets[0].starts_with(&[0, 0, 1]));
	}

	/// Regression: openh264 creates its encoder lazily on the first frame and
	/// rejects `SetOption` with `cmInitExpected` until then. A retune before any
	/// frame must be deferred to the first encode, not reported as a failure.
	#[test]
	#[cfg(feature = "openh264")]
	fn set_bitrate_before_the_first_frame_is_deferred() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		let halved = encoder.bitrate().scaled(0.5);
		encoder.set_bitrate(halved).expect("a retune before the first frame");
		assert_eq!(encoder.bitrate(), halved);

		// The deferred rate is applied during this encode, which must still work.
		let frames = encoder.encode_all(&gray_frame(320, 240, 0)).unwrap();
		assert!(!frames.is_empty());

		// And the encoder is live now, so a further retune takes the direct path.
		encoder.set_bitrate(halved.scaled(0.5)).unwrap();
		assert!(encoder.encode_all(&gray_frame(320, 240, 1)).is_ok());
	}

	#[test]
	fn default_bitrate_scales_with_resolution() {
		let small = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap()).resolved_bitrate();
		let large = Config::new(1920, 1080, crate::FrameRate::new(30, 1).unwrap()).resolved_bitrate();
		assert!(large > small);
		assert!(small > moq_net::bandwidth::Rate::ZERO);
	}

	/// The anchors the formula was fit to (720p30 = 4 Mbps, 720p60 = 6 Mbps) and the 16:9 ladder it
	/// derives, in kbps at 30 fps H.264.
	#[test]
	fn default_bitrate_follows_the_formula() {
		let cap = |width, height, fps, codec| {
			let mut config = Config::new(width, height, crate::FrameRate::new(fps, 1).unwrap());
			config.codec = codec;
			config.resolved_bitrate().as_bps() as f64 / 1e6
		};
		let h264 = Codec::H264;
		for (width, height, mbps) in [
			(426, 240, 0.69),
			(640, 360, 1.4),
			(854, 480, 2.3),
			(1280, 720, 4.0),
			(1920, 1080, 6.0),
			(2560, 1440, 7.3),
			(3840, 2160, 8.6),
		] {
			let got = cap(width, height, 30, h264);
			assert!((got - mbps).abs() < 0.1, "{height}p30: {got} Mbps, want {mbps}");
		}
		assert!((cap(1280, 720, 60, h264) - 6.0).abs() < 0.05);
		// Half the frames still cost more than half: 15 fps is 3/4 of 30.
		assert!((cap(1280, 720, 15, h264) / cap(1280, 720, 30, h264) - 0.75).abs() < 1e-3);
		assert!((cap(1280, 720, 30, Codec::H265) / cap(1280, 720, 30, h264) - 0.7).abs() < 1e-3);
		assert!((cap(1280, 720, 30, Codec::Av1) / cap(1280, 720, 30, h264) - 0.6).abs() < 1e-3);
		// It levels off below 10 Mbps at 30 fps however large the picture.
		assert!(cap(16384, 8640, 30, h264) < 10.0);
	}

	/// A backend that holds each frame back by one, like the Media Foundation MFT:
	/// `encode` readies the *previous* frame's access unit and `flush` the last.
	/// The payload is the frame's timestamp in microseconds, so a test can tell
	/// which frame a packet came from independently of what it's stamped with.
	#[derive(Default)]
	struct Delayed {
		held: Option<Encoded>,
		ready: VecDeque<Encoded>,
	}

	impl backend::Backend for Delayed {
		fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
			let payload = bytes::Bytes::from(frame.timestamp.as_micros().unwrap().to_string());
			self.ready
				.extend(self.held.replace(Encoded::new(frame.timestamp, payload, cut)));
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(self.ready.pop_front())
		}

		fn flush(&mut self) -> Result<(), Error> {
			self.ready.extend(self.held.take());
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn name(&self) -> &'static str {
			"delayed"
		}
	}

	/// An encoder over a hand-built backend, so a test can pick the buffering
	/// behavior rather than take whatever this machine's hardware does.
	fn encoder_with(backend: Box<dyn backend::Backend>, config: &Config) -> Encoder {
		Encoder {
			rehearsal: backend.rehearsal(),
			backend,
			codec: config.codec,
			size: config.size(),
			bitrate: config.resolved_bitrate(),
			color: config.resolved_color(),
			pending_cut: false,
			join: Join::new(config),
			resize: config.resolved_resize(),
			#[cfg(target_os = "linux")]
			input: None,
			_thread_bound: PhantomData,
		}
	}

	/// Rehearses the first frame like NVENC, readies each frame's output with it, and
	/// records the luma and cut every picture reached the codec with. It refuses the
	/// pictures `fail` counts to.
	struct Rehearsing {
		log: std::sync::Arc<std::sync::Mutex<Vec<(u8, bool)>>>,
		fail: Vec<usize>,
		ready: VecDeque<Encoded>,
	}

	impl backend::Backend for Rehearsing {
		fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
			let mut log = self.log.lock().unwrap();
			log.push((frame.surface.to_i420()?.y()[0], cut));
			if self.fail.contains(&(log.len() - 1)) {
				return Err(Error::codec(anyhow::anyhow!("refused")));
			}
			let payload = bytes::Bytes::from(log.len().to_string());
			self.ready.push_back(Encoded::new(frame.timestamp, payload, cut));
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(self.ready.pop_front())
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn rehearsal(&self) -> Option<u32> {
			Some(2)
		}

		fn name(&self) -> &'static str {
			"rehearsing"
		}
	}

	/// The first frame goes in, then the flat pictures, then the first frame again as
	/// a keyframe, and only that last one comes out. Later frames go in once. An
	/// opening that failed is rehearsed again, since nothing came of it.
	#[test]
	fn the_first_frame_is_rehearsed() {
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let picture = |index: u64| {
			let size = config.size();
			let i420 = I420::new(size, vec![index as u8 + 10; I420::len(size).unwrap()]).unwrap();
			Frame::new(
				moq_net::Timestamp::from_micros(index * 33_333).unwrap(),
				Surface::I420(i420),
			)
		};
		let opening = |luma| [(luma, true), (128, false), (128, false), (luma, true)];

		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let backend = |fail| {
			Box::new(Rehearsing {
				log: log.clone(),
				fail,
				ready: VecDeque::new(),
			})
		};
		let mut encoder = encoder_with(backend(Vec::new()), &config);
		let units = [encoder.encode_all(&picture(0)), encoder.encode_all(&picture(1))].map(|units| {
			units
				.unwrap()
				.iter()
				.map(|unit| unit.payload.clone())
				.collect::<Vec<_>>()
		});
		assert_eq!(units, [vec!["4"], vec!["5"]]);
		assert_eq!(
			std::mem::take(&mut *log.lock().unwrap()),
			[&opening(10)[..], &[(11, false)]].concat()
		);

		let mut encoder = encoder_with(backend(vec![3]), &config);
		encoder.encode(&picture(0)).expect_err("the opening is refused");
		let units = encoder.encode_all(&picture(1)).unwrap();
		assert_eq!(units.len(), 1);
		assert_eq!(units[0].timestamp, picture(1).timestamp);
		assert_eq!(*log.lock().unwrap(), [opening(10), opening(11)].concat());
	}

	/// Scales every surface itself, the way NVENC scales CUDA frames into its
	/// input, and records the size each frame reached it at.
	struct Scaling {
		sizes: std::sync::Arc<std::sync::Mutex<Vec<Size>>>,
	}

	impl backend::Backend for Scaling {
		fn encode(&mut self, frame: &Frame, _cut: bool) -> Result<(), Error> {
			self.sizes.lock().unwrap().push(frame.size());
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn scales(&self, _surface: &crate::Surface) -> bool {
			true
		}

		fn name(&self) -> &'static str {
			"scaling"
		}
	}

	/// A backend that scales the frame itself is handed it at its own size, but
	/// the frame is held to the space it would have after `Frame::resize`: an
	/// unlabelled 720p frame is BT.709, which a 480p encoder would label BT.601.
	#[test]
	fn a_frame_the_backend_scales_keeps_its_implied_color() {
		use crate::Color;

		let unlabelled = |size: Size| {
			let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
			Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::I420(i420))
		};
		let mut config = Config::new(640, 480, crate::FrameRate::new(30, 1).unwrap());
		config.resize = Some(crate::resize::Config::default());
		let sizes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let mut encoder = encoder_with(Box::new(Scaling { sizes: sizes.clone() }), &config);

		let err = encoder
			.encode(&unlabelled(Size::new(1280, 720)))
			.expect_err("an implied BT.709 frame is refused");
		assert!(
			matches!(
				err,
				Error::ColorMismatch {
					frame: Color::BT709,
					encoder: Color::BT601
				}
			),
			"{err}"
		);

		// Within the same space, the backend gets the frame unscaled.
		encoder.encode(&unlabelled(Size::new(704, 576))).unwrap();
		encoder.encode(&unlabelled(Size::new(640, 480))).unwrap();
		assert_eq!(*sizes.lock().unwrap(), [Size::new(704, 576), Size::new(640, 480)]);
	}

	/// Records the cut flag each frame reached the codec with, so a test can
	/// check what the encoder actually asked for. `cuts` is whether it claims to
	/// honor one, the way a V4L2 driver without the force-keyframe control does
	/// not.
	struct Recorder {
		log: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
		cuts: bool,
	}

	impl backend::Backend for Recorder {
		fn encode(&mut self, _frame: &Frame, cut: bool) -> Result<(), Error> {
			self.log.lock().unwrap().push(cut);
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			self.cuts
		}

		fn name(&self) -> &'static str {
			"recorder"
		}
	}

	/// Group boundaries are automatic, so an untouched encoder forces none. A cut
	/// is held until a frame arrives (callers decide a group boundary before they
	/// have the frame that opens it), collapses if made twice, and clears
	/// afterwards rather than cutting every frame from then on.
	#[test]
	fn a_cut_waits_for_the_next_frame_then_clears() {
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let backend = Recorder {
			log: log.clone(),
			cuts: true,
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		// Nothing asked for: `Config::join` places the boundaries on its own.
		encoder.encode_all(&gray_frame(320, 240, 0)).unwrap();

		// Asked twice before a frame exists: one cut, on the next frame.
		encoder.cut().unwrap();
		encoder.cut().unwrap();
		encoder.encode_all(&gray_frame(320, 240, 1)).unwrap();

		// And it does not carry into the frame after.
		encoder.encode_all(&gray_frame(320, 240, 2)).unwrap();

		assert_eq!(*log.lock().unwrap(), vec![false, true, false]);
	}

	/// Repeated boundaries each reach the codec: a cut per group is what a
	/// transcode rung asks for, and a request that only worked once would leave
	/// every later group opening on a delta frame.
	#[test]
	fn every_cut_reaches_the_codec() {
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let backend = Recorder {
			log: log.clone(),
			cuts: true,
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		for i in 0..6 {
			if i % 3 == 0 {
				encoder.cut().unwrap();
			}
			encoder.encode_all(&gray_frame(320, 240, i)).unwrap();
		}

		assert_eq!(*log.lock().unwrap(), vec![true, false, false, true, false, false]);
	}

	/// A backend that cannot force a boundary refuses the cut itself, up front,
	/// rather than queueing a request its codec would ignore. The V4L2 backend
	/// used to disable the request quietly and let groups fall on the driver's
	/// own interval, which only the subscriber could tell apart from a cut that
	/// worked.
	#[test]
	fn a_backend_that_cannot_cut_refuses_up_front() {
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let backend = Recorder {
			log: log.clone(),
			cuts: false,
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		let err = encoder.cut().expect_err("the backend cannot cut");
		assert!(
			matches!(err, Error::CutUnsupported("recorder")),
			"unexpected error: {err:?}"
		);
		assert!(!encoder.pending_cut, "a refused cut must not be queued");

		// The refusal names the backend, so a log line says which one to blame.
		assert!(err.to_string().contains("recorder"), "{err}");

		// Encoding carries on at the backend's own boundaries; the refusal is the
		// caller's to act on, not a broken encoder.
		encoder.encode_all(&gray_frame(320, 240, 0)).unwrap();
		assert_eq!(*log.lock().unwrap(), vec![false]);
	}

	/// A 320x240 gray frame at `micros`, for a source whose rate varies.
	fn gray_at(micros: u64) -> Frame {
		let surface = Surface::rgba(&gray_rgba(320, 240), Size::new(320, 240)).unwrap();
		Frame::new(moq_net::Timestamp::from_micros(micros).unwrap(), surface)
	}

	/// A source slower than the configured rate (a camera dropping frames in low
	/// light) still opens a group every join, by its timestamps: no group holds a
	/// frame a join past its keyframe, so it overshoots by less than one of its
	/// frames, and none closes more than half a configured frame early. A backend
	/// that cannot cut is never asked to.
	#[test]
	fn a_slow_source_keys_by_time() {
		let config = Config {
			join: std::time::Duration::from_secs(1),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		// 30 fps, then 20, then 12.5, then 24, the rates a camera drifts through as
		// the light changes.
		let mut times = Vec::new();
		let mut micros = 0u64;
		for (interval, count) in [(33_333, 45), (50_000, 50), (80_000, 30), (41_667, 60)] {
			for _ in 0..count {
				times.push(micros);
				micros += interval;
			}
		}

		for cuts in [true, false] {
			let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
			let backend = Recorder { log: log.clone(), cuts };
			let mut encoder = encoder_with(Box::new(backend), &config);
			for &micros in &times {
				encoder.encode_all(&gray_at(micros)).unwrap();
			}
			let log = log.lock().unwrap();
			if !cuts {
				assert!(log.iter().all(|cut| !cut), "a backend that cannot cut was asked to");
				continue;
			}

			let mut key = times[0];
			for (&micros, &cut) in times.iter().zip(log.iter()).skip(1) {
				if cut {
					assert!(
						micros - key + 16_667 >= 1_000_000,
						"the group at {key}us closed at {micros}us"
					);
					key = micros;
				} else {
					assert!(
						micros - key < 1_000_000,
						"the group at {key}us holds a frame at {micros}us"
					);
				}
			}
		}
	}

	/// A source at the configured rate keys on the same frames as the backend's
	/// own count, however its timestamps jitter, so measuring by time adds none.
	#[test]
	fn a_jittery_source_at_the_configured_rate_keys_on_the_count() {
		let config = Config {
			join: std::time::Duration::from_secs(1),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let backend = Recorder {
			log: log.clone(),
			cuts: true,
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		// Up to a quarter frame either way, so neither end of a group can pull it
		// past half a frame.
		let jitter = [0, 8_000, -8_000, 5_000, -5_000];
		for i in 0..120u64 {
			let micros = (i * 33_333)
				.checked_add_signed(jitter[i as usize % jitter.len()])
				.unwrap();
			encoder.encode_all(&gray_at(micros)).unwrap();
		}

		let log = log.lock().unwrap();
		let cuts: Vec<usize> = (0..log.len()).filter(|&i| log[i]).collect();
		assert_eq!(cuts, [30, 60, 90]);
	}

	/// Keys on its own every `interval` frames, restarting the count at a cut the
	/// way a real codec's GOP does, and records the cut flag each frame came with.
	struct Counting {
		log: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
		interval: u32,
		count: u32,
		ready: VecDeque<Encoded>,
	}

	impl backend::Backend for Counting {
		fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
			self.log.lock().unwrap().push(cut);
			let keyframe = cut || self.count.is_multiple_of(self.interval);
			self.count = if keyframe { 1 } else { self.count + 1 };
			self.ready
				.push_back(Encoded::new(frame.timestamp, bytes::Bytes::new(), keyframe));
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(self.ready.pop_front())
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn name(&self) -> &'static str {
			"counting"
		}
	}

	/// A source faster than the configured rate reaches the backend's count before
	/// the join, and each keyframe the backend places restarts the clock, so the
	/// encoder forces none between them.
	#[test]
	fn a_fast_source_keys_on_the_backend_count() {
		let config = Config {
			join: std::time::Duration::from_secs(1),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let backend = Counting {
			log: log.clone(),
			interval: config.keyframe_interval(),
			count: 0,
			ready: VecDeque::new(),
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		// Three seconds at 60 fps: the backend keys every half second.
		for i in 0..180 {
			encoder.encode_all(&gray_at(i * 16_667)).unwrap();
		}
		assert!(log.lock().unwrap().iter().all(|cut| !cut));
	}

	/// A timestamp behind the last keyframe starts a new timeline: the next
	/// keyframe comes a join after the jump, not once the source catches up with
	/// where it was.
	#[test]
	fn a_jump_back_restarts_the_join() {
		let config = Config {
			join: std::time::Duration::from_secs(1),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let backend = Recorder {
			log: log.clone(),
			cuts: true,
		};
		let mut encoder = encoder_with(Box::new(backend), &config);

		for i in 0..20 {
			encoder.encode_all(&gray_at(10_000_000 + i * 33_333)).unwrap();
		}
		for i in 0..40 {
			encoder.encode_all(&gray_at(i * 33_333)).unwrap();
		}

		let log = log.lock().unwrap();
		let cuts: Vec<usize> = (0..log.len()).filter(|&i| log[i]).collect();
		assert_eq!(cuts, [50], "a join after the jump at frame 20");
	}

	/// openh264 keys where the join asks and restarts its own count there, so a
	/// 20 fps source on a 30 fps config keys every 20 frames, with no stray IDR
	/// on the 30-frame count in between.
	#[test]
	#[cfg(feature = "openh264")]
	fn openh264_keys_a_slow_source_by_time() {
		let config = Config {
			backend: Backend::Software,
			join: std::time::Duration::from_secs(1),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();

		let mut keys = Vec::new();
		for i in 0..70 {
			for encoded in encoder.encode_all(&gray_at(i * 50_000)).unwrap() {
				if encoded.keyframe {
					keys.push(encoded.timestamp.as_micros().unwrap() / 50_000);
				}
			}
		}
		assert_eq!(keys, [0, 20, 40, 60]);
	}

	/// A join of zero opens no group, so it is refused at open rather than
	/// handed to a backend, each of which would do something different with it
	/// (openh264 keys every frame, V4L2 rejects the control, VideoToolbox reads
	/// it as unlimited).
	#[test]
	fn a_zero_join_is_refused() {
		let config = Config {
			join: std::time::Duration::ZERO,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let Err(err) = Encoder::new(&config) else {
			panic!("an empty group cannot open");
		};
		assert!(matches!(err, Error::ZeroJoin), "unexpected error: {err:?}");
	}

	/// A quantizer past 51 or a floor above the ceiling is refused at open,
	/// before any backend reads it, and the bounds every backend takes open.
	#[test]
	fn an_invalid_qp_is_refused() {
		let at = |qp| Config {
			backend: Backend::Named("definitely_not_a_codec".into()),
			qp,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		for qp in [
			Qp::default().with_min(52),
			Qp::default().with_max(52),
			Qp::default().with_min(35).with_max(34),
		] {
			let err = Encoder::new(&at(qp)).err().expect("refused");
			assert!(matches!(err, Error::UnsupportedConfig(_)), "{qp:?}: {err:?}");
		}
		for qp in [
			Qp::default(),
			Qp::default().with_min(0).with_max(51),
			Qp::default().with_min(34).with_max(34),
		] {
			// Past the check, to the backend lookup that fails on the name.
			let err = Encoder::new(&at(qp)).err().expect("no such backend");
			assert!(matches!(err, Error::UnknownEncoder { .. }), "{qp:?}: {err:?}");
		}
	}

	/// The catalog declares the join after rounding to whole frames, since that
	/// is the spacing the stream actually has: a fractional frame rate stretches
	/// the default two seconds, and a positive join shorter than a frame rounds
	/// up to one frame rather than down to none. Nanoseconds round up too, so
	/// the declaration never undercuts the stream.
	#[test]
	fn the_effective_join_is_whole_frames() {
		let join = |ms, framerate| {
			let config = Config {
				join: std::time::Duration::from_millis(ms),
				..Config::new(320, 240, framerate)
			};
			(config.keyframe_interval(), config.effective_join())
		};
		let ntsc = crate::FrameRate::new(30_000, 1001).unwrap();
		let thirty = crate::FrameRate::new(30, 1).unwrap();
		assert_eq!(join(2000, ntsc), (60, std::time::Duration::from_millis(2002)));
		assert_eq!(join(2000, thirty), (60, std::time::Duration::from_secs(2)));
		assert_eq!(join(1, thirty), (1, std::time::Duration::from_nanos(33_333_334)));
	}

	/// `cut()` has to reach the codec on a *warm* encoder, which is the case that
	/// matters: a fresh one emits an IDR on its first frame regardless, so only a
	/// mid-stream request proves the plumbing works. Runs on openh264, so this
	/// holds on every platform rather than only where hardware exists.
	#[test]
	#[cfg(feature = "openh264")]
	fn a_mid_stream_cut_emits_an_idr() {
		let config = Config {
			backend: Backend::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		// A join far longer than the run, so any IDR here was asked for rather than
		// inserted on schedule.
		let mut encoder = Encoder::new(&Config {
			join: std::time::Duration::from_secs(60),
			..config
		})
		.unwrap();

		let mut per_frame = Vec::new();
		for i in 0..6 {
			// Frame 0 opens the stream; ask again at frame 3, mid-stream.
			if i == 3 {
				encoder.cut().unwrap();
			}
			let encoded = encoder.encode_all(&gray_frame(320, 240, i)).unwrap();
			let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
			per_frame.push(nal_types(&joined));
		}

		// The requested frame is a self-contained IDR: SPS (7) and PPS (8) inline
		// ahead of an IDR slice (5), which is what avc3 promises a joining subscriber.
		let asked = &per_frame[3];
		assert!(asked.contains(&5), "the requested frame is not an IDR: {asked:?}");
		assert!(asked.contains(&7), "no SPS with the requested IDR: {asked:?}");
		assert!(asked.contains(&8), "no PPS with the requested IDR: {asked:?}");

		// And the frames around it stay delta frames, so the request keyed exactly
		// one: keying every frame would pass the assertions above while destroying
		// the bitrate.
		for i in [1, 2, 4, 5] {
			assert!(
				!per_frame[i].contains(&5),
				"frame {i} was keyed without being asked: {:?}",
				per_frame[i]
			);
		}
	}

	/// A backend whose every encode fails, to pin what survives one.
	struct Failing;

	impl backend::Backend for Failing {
		fn encode(&mut self, _frame: &Frame, _cut: bool) -> Result<(), Error> {
			Err(Error::codec(anyhow::anyhow!("no")))
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn can_cut(&self) -> bool {
			true
		}

		fn name(&self) -> &'static str {
			"failing"
		}
	}

	/// A cut outlives an encode that produced no picture, whether it was rejected
	/// up front (wrong size) or failed in the backend. Dropping it would leave the
	/// next frame unkeyed, so a subscriber waits out a whole GOP for a starting
	/// point the caller already asked for.
	#[test]
	fn a_failed_encode_keeps_the_cut() {
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());

		let mut encoder = encoder_with(Box::new(Failing), &config);
		encoder.cut().unwrap();
		assert!(encoder.encode_all(&gray_frame(320, 240, 0)).is_err());
		assert!(encoder.pending_cut, "the backend error swallowed the request");

		// Rejected before the backend ever sees it, for the same reason.
		let mut encoder = encoder_with(Box::new(Delayed::default()), &config);
		encoder.cut().unwrap();
		assert!(encoder.encode_all(&gray_frame(640, 480, 0)).is_err());
		assert!(encoder.pending_cut, "the size check swallowed the request");

		// ...and the next frame that does go through claims it.
		encoder.encode_all(&gray_frame(320, 240, 1)).unwrap();
		assert!(!encoder.pending_cut);
	}

	/// Regression: a backend that buffers hands back an earlier frame's access
	/// unit, so the timestamp has to ride through the encoder with the picture.
	/// Stamping output with whatever frame is going in at the time (or the tail
	/// with one arbitrary time) shifts every packet by the encoder delay and
	/// collapses the drained tail onto a single instant.
	#[test]
	fn a_buffering_backend_keeps_each_frames_timestamp() {
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut encoder = encoder_with(Box::new(Delayed::default()), &config);

		// The packet handed back while frame `i` goes in belongs to frame `i - 1`, so
		// it has to be stamped one frame back. Stamping at the call site (the only
		// option when encode just returned bytes) would shift the whole stream.
		for i in 0..5 {
			let encoded = encoder.encode_all(&gray_frame(320, 240, i)).unwrap();
			if i == 0 {
				assert!(encoded.is_empty(), "the first frame is still buffered");
				continue;
			}
			assert_eq!(encoded.len(), 1);
			assert_eq!(encoded[0].timestamp, at(i - 1));
			// And the packet really is the earlier frame's, not a mis-stamped copy of
			// the one going in.
			assert_eq!(
				&encoded[0].payload[..],
				at(i - 1).as_micros().unwrap().to_string().as_bytes()
			);
		}

		// The tail: frame 4 never came back from an encode call, so `flush` drains
		// it, still carrying its own time rather than one the caller picks.
		let tail = encoder.flush_all().unwrap();
		assert_eq!(tail.len(), 1);
		assert_eq!(tail[0].timestamp, at(4));
		assert!(
			encoder_with(Box::new(Delayed::default()), &config)
				.flush_all()
				.unwrap()
				.is_empty()
		);
	}

	/// A group has to contain its own frames. A codec that pipelines is still
	/// holding the last of them when the group ends, so the boundary flushes it;
	/// without that they surface in the *next* group, ahead of its keyframe, where
	/// a subscriber joining there cannot decode them.
	///
	/// The encoder stays usable afterwards: a live track flushes at every group
	/// and keeps going.
	#[test]
	fn a_flush_empties_a_pipelined_backend_and_leaves_it_running() {
		let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut encoder = encoder_with(Box::new(Delayed::default()), &config);

		let mut group = Vec::new();
		for i in 0..3 {
			group.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
		}
		group.extend(encoder.flush_all().unwrap());

		// All three frames land in the group they belong to, in order.
		let times: Vec<_> = group.iter().map(|packet| packet.timestamp).collect();
		assert_eq!(times, vec![at(0), at(1), at(2)], "the group lost or reordered frames");

		// The next group starts clean: nothing carried over, and the encoder still
		// takes frames.
		let mut next = encoder.encode_all(&gray_frame(320, 240, 3)).unwrap();
		assert!(next.is_empty(), "frame 3 is buffered, so nothing comes back yet");
		next.extend(encoder.flush_all().unwrap());
		let times: Vec<_> = next.iter().map(|packet| packet.timestamp).collect();
		assert_eq!(times, vec![at(3)], "the flush left something behind");
	}

	/// The hardware encoder states the color space too, and states the one the
	/// pixels were actually converted into. VideoToolbox takes the three
	/// properties as a request, so read the SPS back rather than trusting that it
	/// honored them.
	#[cfg(apple)]
	#[test]
	fn videotoolbox_sps_declares_the_color_space() {
		use super::backend::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, declared_color};

		for (size, described) in [
			(Size::new(640, 480), BT601_DESCRIBED),
			(Size::new(1920, 1080), BT709_DESCRIBED),
		] {
			let config = Config {
				backend: Backend::Named("videotoolbox".into()),
				..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
			};
			let mut encoder = Encoder::new(&config).expect("videotoolbox is available on macOS");

			let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
			let surface = crate::frame::Surface::rgba(&rgba, size).unwrap();
			encoder.cut().unwrap();
			let frames = encoder
				.encode_all(&Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), surface))
				.unwrap();

			let keyframe = frames.first().expect("a keyframe");
			assert_eq!(declared_color(&keyframe.payload), Some(described), "{size} SPS");
		}
	}

	/// Resizing across the standard-definition boundary keeps the pixels' color
	/// space but moves the encoder into another one, which would emit BT.709
	/// pixels under a BT.601 label. The encoder refuses that frame, and
	/// `Config::color` pins the real space so the bitstream says so.
	#[test]
	#[cfg(feature = "openh264")]
	fn config_color_pins_the_space_a_resize_carried() {
		use super::backend::test_util::{BT709_DESCRIBED, declared_color};
		use crate::Color;

		let big = Size::new(1280, 720);
		let small = Size::new(640, 480);

		// Converted at 720p, so the samples are BT.709.
		let rgba = vec![0x80u8; big.pixels() as usize * 4];
		let frame = Frame::new(
			moq_net::Timestamp::from_micros(0).unwrap(),
			crate::frame::Surface::rgba(&rgba, big).unwrap(),
		);
		let scaled = frame.resize(small, &crate::resize::Config::default()).unwrap();
		assert_eq!(scaled.surface.color(), Some(Color::BT709), "resize keeps the space");

		// Left to infer, a 480p encoder would write BT.601 over those BT.709
		// samples, so it refuses them instead.
		let config = Config {
			backend: Backend::Software,
			..Config::new(small.width, small.height, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();
		encoder.cut().unwrap();
		let err = encoder.encode_all(&scaled).expect_err("a mismatched frame is refused");
		assert!(
			matches!(
				err,
				Error::ColorMismatch {
					frame: Color::BT709,
					encoder: Color::BT601
				}
			),
			"{err}"
		);

		// Declaring the real space fixes the label.
		let config = Config {
			backend: Backend::Software,
			color: Some(Color::BT709),
			..Config::new(small.width, small.height, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).unwrap();
		encoder.cut().unwrap();
		let frames = encoder.encode_all(&scaled).expect("a declared space encodes");

		let keyframe = frames.first().expect("a keyframe");
		assert_eq!(declared_color(&keyframe.payload), Some(BT709_DESCRIBED));
	}

	/// A transcode takes the space from the source's SPS, not from either size.
	/// The decoder (openh264, which reports none) labels its pictures with the
	/// signalled space, even where the source's size would guess another: they
	/// convert back to the red they started as. A rung whose size guesses a
	/// different space re-signals the source's, or refuses to mislabel it,
	/// BT.2020 PQ and HLG included.
	#[test]
	#[cfg(feature = "openh264")]
	fn transcode_keeps_the_space_the_source_signalled() {
		use super::backend::test_util::{Described, declared_color};
		use crate::Color;
		use crate::color::{Matrix, Primaries, Range, Transfer};

		let hdr = |transfer| Color {
			matrix: Matrix::Bt2020,
			range: Range::Limited,
			primaries: Primaries::Bt2020,
			transfer,
		};
		let rate = crate::FrameRate::new(30, 1).unwrap();
		let red = [255u8, 0, 0];
		// Only the height picks the guess, so the frames are narrow to keep the codec and the
		// scaler cheap.
		for (source, rung, color) in [
			// The source's own guess, scaled across 576 lines.
			(Size::new(160, 720), Size::new(80, 480), Color::BT709),
			// Spaces neither size would guess.
			(Size::new(160, 720), Size::new(240, 1080), Color::BT601),
			(
				Size::new(80, 480),
				Size::new(160, 720),
				Color::BT709.with_range(Range::Full),
			),
			// HDR survives the round trip with its primaries and curve.
			(Size::new(160, 720), Size::new(80, 480), hdr(Transfer::Pq)),
			(
				Size::new(80, 480),
				Size::new(160, 720),
				hdr(Transfer::Hlg).with_range(Range::Full),
			),
		] {
			let codes = color.code_points();
			let described = || Described {
				primaries: codes.primaries,
				transfer: codes.transfer,
				matrix: codes.matrix,
				full_range: color.range == Range::Full,
			};

			// Solid red, converted in `color` rather than in the size guess.
			let [y, u, v] = color.coefficients().apply(red);
			let luma = source.pixels() as usize;
			let mut data = vec![y; luma];
			data.extend(std::iter::repeat_n(u, luma / 4));
			data.extend(std::iter::repeat_n(v, luma / 4));
			let frame = Frame::new(at(0), Surface::I420(I420::new(source, data).unwrap().with_color(color)));

			let config = Config {
				backend: Backend::Software,
				color: Some(color),
				..Config::new(source.width, source.height, rate)
			};
			let mut encoder = Encoder::new(&config).unwrap();
			encoder.cut().unwrap();
			let mut encoded = encoder.encode_all(&frame).unwrap();
			encoded.extend(encoder.flush_all().unwrap());
			assert_eq!(
				declared_color(&encoded[0].payload),
				Some(described()),
				"{source} source SPS"
			);

			let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				in_band: true,
				profile: 0x42,
				constraints: 0xc0,
				level: 0x1f,
			});
			let mut decode = crate::decode::Config::new();
			decode.backend = crate::decode::Backend::Software;
			let mut decoder = crate::decode::Decoder::new(&catalog, &decode).unwrap();
			let mut decoded = Vec::new();
			for unit in &encoded {
				decoded.extend(
					decoder
						.decode_all(&unit.payload, unit.timestamp, unit.keyframe)
						.unwrap(),
				);
			}
			decoded.extend(decoder.flush_all().unwrap());
			let picture = decoded.first().expect("a decoded picture");
			assert_eq!(picture.surface.color(), Some(color), "{source} decoded label");

			// The label is the one the samples were made in, so they read back as red.
			let rgba = picture.surface.to_rgba(&crate::convert::Config::default()).unwrap();
			let center = (rgba.stride() * source.height as usize / 2) + source.width as usize / 2 * 4;
			for (channel, expected) in red.iter().enumerate() {
				let actual = rgba.data()[center + channel];
				assert!(
					actual.abs_diff(*expected) <= 8,
					"{source} {color:?} channel {channel}: {actual}, expected {expected}"
				);
			}

			let scaled = picture.resize(rung, &crate::resize::Config::default()).unwrap();
			assert_eq!(scaled.surface.color(), Some(color), "{rung} rung label");

			// Left to the rung's size guess, the encoder refuses rather than mislabel.
			let mut guessed = Encoder::new(&Config {
				backend: Backend::Software,
				..Config::new(rung.width, rung.height, rate)
			})
			.unwrap();
			assert!(matches!(
				guessed.encode_all(&scaled),
				Err(Error::ColorMismatch { frame, .. }) if frame == color
			));

			// Opened from the frame's label, the rung signals the source's space.
			let mut encoder = Encoder::new(&Config {
				backend: Backend::Software,
				color: scaled.surface.color(),
				..Config::new(rung.width, rung.height, rate)
			})
			.unwrap();
			encoder.cut().unwrap();
			let encoded = encoder.encode_all(&scaled).unwrap();
			assert_eq!(
				declared_color(&encoded[0].payload),
				Some(described()),
				"{rung} rung SPS"
			);
		}
	}

	#[cfg(all(target_os = "windows", feature = "capture", feature = "openh264"))]
	#[test]
	#[ignore = "requires Windows WGC video processing and a Media Foundation hardware H.264 encoder"]
	fn wgc_nv12_encodes_with_matching_color_on_gpu_and_software() {
		use crate::frame::d3d11;

		let device = d3d11::create_device(None).expect("D3D11 hardware device");
		for (size, color) in [
			(Size::new(640, 480), crate::Color::BT601),
			(Size::new(1280, 720), crate::Color::BT709),
		] {
			let pixels = [0, 0, 255, 255].repeat(size.pixels() as usize);
			let source = d3d11::upload_bgra(&device, size, &pixels);
			for backend in ["mediafoundation", "openh264"] {
				let texture = d3d11::Texture::capture(&device, &source, size, None).expect("BGRA to NV12");
				let frame = Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::Texture(texture));
				let config = Config {
					backend: Backend::Named(backend.into()),
					color: frame.surface.color(),
					..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
				};
				let mut encoder = Encoder::new(&config).expect("requested encoder must be available");
				assert_eq!(encoder.name(), backend);
				let mut encoded = encoder.encode_all(&frame).expect("encode WGC texture");
				encoded.extend(encoder.flush_all().unwrap());
				assert!(!encoded.is_empty(), "{backend} must produce a frame");
				// OpenH264 writes the requested description. Media Foundation can
				// omit it, so capture must also work with the size-inferred space.
				if backend == "openh264" {
					assert!(
						encoded
							.iter()
							.any(|unit| super::backend::test_util::declared_color(&unit.payload).is_some()),
						"{backend} {size}: the SPS must describe its color"
					);
				}

				// Decode rather than compare SPS code points: Media Foundation names
				// BT.601 with one enum, which a driver may write as matrix 5 or 6
				// (the same matrix), so only the space a decoder reads is portable.
				let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
					in_band: true,
					profile: 0x42,
					constraints: 0xc0,
					level: 0x1f,
				});
				let mut decode = crate::decode::Config::new();
				decode.backend = crate::decode::Backend::Software;
				let mut decoder = crate::decode::Decoder::new(&catalog, &decode).unwrap();
				let mut decoded = Vec::new();
				for unit in &encoded {
					decoded.extend(
						decoder
							.decode_all(&unit.payload, unit.timestamp, unit.keyframe)
							.unwrap(),
					);
				}
				decoded.extend(decoder.flush_all().unwrap());
				let picture = decoded.first().expect("a decoded picture");
				assert_eq!(picture.surface.color(), Some(color), "{backend} {size} decoded label");
				let rgba = picture.surface.to_rgba(&crate::convert::Config::default()).unwrap();
				let center = (rgba.stride() * size.height as usize / 2) + size.width as usize / 2 * 4;
				for (channel, expected) in [255u8, 0, 0].iter().enumerate() {
					let actual = rgba.data()[center + channel];
					assert!(
						actual.abs_diff(*expected) <= 8,
						"{backend} {size} channel {channel}: {actual}, expected {expected}"
					);
				}
			}
		}
	}
}

#[cfg(all(test, target_os = "linux"))]
mod external_tests {
	use super::*;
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
		let config = {
			let mut config = Config::new(320, 240, FrameRate::new(30, 1).unwrap());
			config.backend = Backend::Named("probe".into());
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

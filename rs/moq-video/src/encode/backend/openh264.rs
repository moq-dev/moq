//! Software H.264 backend via Cisco's openh264 (vendored, statically linked).
//!
//! The fallback when no hardware encoder is available. Emits Annex-B with
//! in-band SPS/PPS, ready for `moq_mux::codec::h264::Import` in avc3 mode.
//!
//! openh264 has no constant-quality mode: `RC_QUALITY_MODE` targets the
//! bitrate the same way `RC_BITRATE_MODE` does, and coded the test clips within
//! 1% of it. Its rate control does honor a quantizer floor, so the target is the
//! cap and the floor ([`MIN_QP`] unless [`Config::qp`] sets another) is the
//! quality: a scene that needs more bits than the cap gets a coarser quantizer,
//! up to the ceiling, and one the floor already codes cleanly spends less.
//!
//! It holds that cap by skipping frames, coding a frame that would overshoot to
//! nothing, unless [`Config::frame_drops`] rules that out.
//!
//! The quantizer of a new encoder's first keyframe comes from a table of bits
//! per pixel, and every later one from what the last keyframe cost. A rung that
//! opens an encoder per viewer or per fetched group would show that guess at
//! each group boundary, so the first picture is measured before it is coded.

use std::collections::VecDeque;

use bytes::Bytes;
use openh264::OpenH264API;
use openh264::encoder::{
	BitRate, ColorPrimaries, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
	MatrixCoefficients, QpRange, RateControlMode, TransferCharacteristics, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;
use openh264_sys2::{
	ENCODER_OPTION_BITRATE, ENCODER_OPTION_RC_FRAME_SKIP, ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SBitrateInfo,
	SEncParamExt, SPATIAL_LAYER_ALL,
};
#[cfg(test)]
use openh264_sys2::{ENCODER_OPTION_COMPLEXITY, LOW_COMPLEXITY, MEDIUM_COMPLEXITY};

use super::super::encoder::{Applied, Config, FrameDrops, Preset};
use super::{Backend, Encoded};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "openh264";

/// The finest quantizer the rate control may pick, which is what caps quality
/// and lets a calm scene fall below the bitrate: the coarsest that kept a
/// 720p30 talking head at VMAF 95, the usual mark for transparent. At a 4 Mbit/s
/// cap it scored 95.1 at 2.5 Mbit/s, against 95.7 at the full 4 Mbit/s with no
/// floor; 23 spent 2.0 Mbit/s for 94.7. The default for [`Qp::min`](crate::encode::Qp::min).
const MIN_QP: u8 = 22;

/// The finest quantizer openh264 codes at whatever it is asked for: it raises
/// a lower floor to this (`GOM_MIN_QP_MODE`).
const CODEC_MIN_QP: u8 = 12;

/// openh264 builds the underlying encoder lazily on the first frame and rejects
/// `SetOption` with `cmInitExpected` until it exists.
enum State {
	/// No frame has gone through yet, so any rate set before the first frame
	/// waits here and is applied once the encoder exists.
	Unstarted {
		max_bitrate: u64,
		pending_bitrate: Option<u64>,
	},
	/// The underlying encoder exists and accepts live `SetOption` calls.
	Started,
}

pub(crate) struct Openh264 {
	encoder: Encoder,
	applied: Applied,
	state: State,
	ready: VecDeque<Encoded>,
}

impl Openh264 {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(config)?))
	}

	fn new(config: &Config) -> Result<Self, Error> {
		let interval = config.keyframe_interval();
		let color = config.resolved_color();
		// State the color space in the SPS so a decoder doesn't fall back to
		// guessing it from the frame height. The SDR curve goes out as BT.709 (1)
		// whatever the matrix, as every backend emits it; see
		// [`Color::code_points`].
		let vui = VuiConfig::new()
			.color_primaries(match color.primaries {
				Primaries::Smpte170m => ColorPrimaries::Smpte170M,
				Primaries::Bt470bg => ColorPrimaries::Bt470BG,
				Primaries::Bt709 => ColorPrimaries::Bt709,
				Primaries::Bt2020 => ColorPrimaries::Bt2020,
			})
			.transfer_characteristics(match color.transfer {
				Transfer::Bt709 => TransferCharacteristics::Bt709,
				Transfer::Pq => TransferCharacteristics::Smpte2084,
				Transfer::Hlg => TransferCharacteristics::Hlg,
			})
			.matrix_coefficients(match color.matrix {
				Matrix::Bt601 => MatrixCoefficients::Smpte170M,
				Matrix::Bt709 => MatrixCoefficients::Bt709,
				Matrix::Bt2020 => MatrixCoefficients::Bt2020Ncl,
			})
			.full_range(color.range == Range::Full);

		// A ceiling finer than openh264 codes cannot be held, so refuse it rather
		// than code coarser than the caller allowed. A floor below it is raised
		// here rather than left to openh264, which reads a floor of 0 as unset and
		// swaps in its default range, lowering the ceiling to 42 as well.
		let (floor, ceiling) = config.qp.resolve(MIN_QP);
		if ceiling < CODEC_MIN_QP {
			return Err(Error::UnsupportedConfig(format!(
				"openh264 codes no finer than QP {CODEC_MIN_QP}, above a ceiling of {ceiling}"
			)));
		}
		let floor = floor.max(CODEC_MIN_QP);
		// openh264's own default is to skip.
		let (skip, skipping) = match config.frame_drops {
			FrameDrops::Allowed => (true, ""),
			FrameDrops::Never => (false, ", no frame skipping"),
		};
		let quantizer = format!("QP {floor}-{ceiling}{skipping}");

		// Measured at 720p and 1080p (see `examples/encode-presets.rs`): Low saves
		// about 1.5 ms and 15% CPU per frame over Medium for under 0.1 dB, and High
		// codes the same stream as Medium, only slower. So Quality gets Medium and
		// reports itself as Balanced.
		let (complexity, applied) = match config.preset {
			Preset::LowLatency => (
				Complexity::Low,
				Applied::new(Preset::LowLatency, format!("low complexity, {quantizer}")),
			),
			Preset::Balanced | Preset::Quality => (
				Complexity::Medium,
				Applied::new(Preset::Balanced, format!("medium complexity, {quantizer}")),
			),
		};
		let applied = applied.with_frame_drops(config.frame_drops);
		let max_bitrate = config.resolved_bitrate().as_bps().min(u32::MAX as u64);
		let cfg = EncoderConfig::new()
			// Restored when we resize the bitstream buffer before the first real frame.
			.background_detection(false)
			.bitrate(BitRate::from_bps(max_bitrate as u32))
			.max_frame_rate(FrameRate::from_hz(config.framerate.as_f64() as f32))
			.rate_control_mode(RateControlMode::Bitrate)
			.qp(QpRange::new(floor, ceiling))
			.skip_frames(skip)
			// Real-time camera: prioritize latency over compression.
			.usage_type(UsageType::CameraVideoRealTime)
			.intra_frame_period(IntraFramePeriod::from_num_frames(interval))
			.complexity(complexity)
			.vui(vui);

		let encoder = Encoder::with_api_config(OpenH264API::from_source(), cfg)
			.map_err(|e| Error::codec(anyhow::anyhow!("openh264 init: {e}")))?;

		tracing::info!(
			encoder = NAME,
			width = config.width,
			height = config.height,
			"opened H.264 encoder"
		);
		Ok(Self {
			encoder,
			applied,
			state: State::Unstarted {
				max_bitrate,
				pending_bitrate: None,
			},
			ready: VecDeque::new(),
		})
	}

	/// Read the rate back off the live encoder, so a test can tell what the
	/// encoder is actually doing rather than what we think we told it.
	#[cfg(test)]
	fn read_bitrate(&mut self) -> i64 {
		let mut info = SBitrateInfo {
			iLayer: SPATIAL_LAYER_ALL,
			iBitrate: 0,
		};
		let status = unsafe {
			let api = self.encoder.raw_api();
			api.get_option(ENCODER_OPTION_BITRATE, std::ptr::from_mut(&mut info).cast())
		};
		assert_eq!(status, 0, "openh264 get bitrate failed");
		info.iBitrate as i64
	}

	/// Read the complexity mode back off the live encoder, like `read_bitrate`.
	#[cfg(test)]
	fn read_complexity(&mut self) -> i32 {
		let mut complexity = -1i32;
		let status = unsafe {
			let api = self.encoder.raw_api();
			api.get_option(ENCODER_OPTION_COMPLEXITY, std::ptr::from_mut(&mut complexity).cast())
		};
		assert_eq!(status, 0, "openh264 get complexity failed");
		complexity
	}

	/// Read the quantizer range back off the live encoder, like `read_bitrate`.
	#[cfg(test)]
	fn read_qp(&mut self) -> (i32, i32) {
		let params = self.read_params().unwrap();
		(params.iMinQp, params.iMaxQp)
	}

	/// Set the rate on the live encoder. Only valid once it exists; see `State`.
	fn apply_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// The safe wrapper only takes a bitrate at construction, so go through the
		// raw API. Safe to do here: the wrapper re-applies its own cached
		// SEncParamExt (which would clobber this) only when the frame dimensions
		// change, and ours are fixed for the encoder's lifetime.
		let mut info = SBitrateInfo {
			iLayer: SPATIAL_LAYER_ALL,
			iBitrate: bitrate.min(i32::MAX as u64) as i32,
		};

		let status = unsafe {
			let api = self.encoder.raw_api();
			api.set_option(ENCODER_OPTION_BITRATE, std::ptr::from_mut(&mut info).cast())
		};
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"openh264 set bitrate to {bitrate}: status {status}"
			)));
		}
		Ok(())
	}

	fn read_params(&mut self) -> Result<SEncParamExt, Error> {
		let mut params = SEncParamExt::default();
		// SAFETY: the live encoder writes one SEncParamExt into params.
		let status = unsafe {
			let api = self.encoder.raw_api();
			api.get_option(
				ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
				std::ptr::from_mut(&mut params).cast(),
			)
		};
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!("openh264 get params: status {status}")));
		}
		Ok(params)
	}

	/// Let rate control skip frames, or not, without resetting it.
	fn set_frame_skip(&mut self, mut skip: bool) -> Result<(), Error> {
		// SAFETY: the live encoder reads one bool.
		let status = unsafe {
			let api = self.encoder.raw_api();
			api.set_option(ENCODER_OPTION_RC_FRAME_SKIP, std::ptr::from_mut(&mut skip).cast())
		};
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"openh264 set frame skipping to {skip}: status {status}"
			)));
		}
		Ok(())
	}

	/// Code `picture` as a keyframe and discard it, so rate control sizes the
	/// real one from what the picture costs instead of from its table. The
	/// discarded bits must not be charged to the stream.
	fn measure(&mut self, picture: &YUVSlices, flat: &YUVSlices) -> Result<(), Error> {
		// With skipping off, the pass leaves the buffer that decides skips alone.
		let skip = self.read_params()?.bEnableFrameSkip;
		self.set_frame_skip(false)?;
		// A keyframe inherits the overdraft of the 8-frame budget it interrupts,
		// here the whole measured picture. The flat keyframe takes that and costs
		// nothing itself, so the real one starts from a full budget. It hardly
		// moves the estimate: openh264 scales the last keyframe's cost by how much
		// more complex the next picture is.
		for discarded in [picture, flat] {
			self.encoder.force_intra_frame();
			self.encoder
				.encode(discarded)
				.map_err(|e| Error::codec(anyhow::anyhow!("openh264 measure: {e}")))?;
		}
		self.encoder.force_intra_frame();
		self.set_frame_skip(skip)
	}

	/// Give the single slice enough room for an incompressible frame.
	fn configure_buffer(&mut self) -> Result<(), Error> {
		let mut params = self.read_params()?;
		// WelsEncodeNal requires 1.5 times the payload for escaping. With load
		// balancing, RequestMemorySvc budgets only about one raw I420 frame and
		// a noisy IDR can tear down the encoder (cmMallocMemeError). Without
		// it the single slice gets twice that space. Restoring background
		// detection forces WelsEncoderParamAdjust to rebuild the buffers and
		// reset rate control and frame counters after the throwaway frame.
		params.bUseLoadBalancing = false;
		params.bEnableBackgroundDetection = true;
		// SAFETY: the encoder copies the parameters and dimensions stay fixed.
		let status = unsafe {
			let api = self.encoder.raw_api();
			api.set_option(
				ENCODER_OPTION_SVC_ENCODE_PARAM_EXT,
				std::ptr::from_mut(&mut params).cast(),
			)
		};
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"openh264 configure buffer: status {status}"
			)));
		}
		Ok(())
	}
}

impl Backend for Openh264 {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		// Software path: needs CPU I420, downloading a GPU surface if necessary.
		let i420 = frame.surface.to_i420()?;
		let (w, h) = (i420.width as usize, i420.height as usize);
		let yuv = YUVSlices::new((i420.y(), i420.u(), i420.v()), (w, h), (w, w / 2, w / 2));

		// The wrapper exposes the native parameters only after encoding. Use
		// a flat picture that fits the initial buffer, then apply any pending
		// rate while preserving the opening maximum and SPS level.
		if let State::Unstarted { pending_bitrate, .. } = self.state {
			let gray = vec![128; w * h];
			let chroma = &gray[..w * h / 4];
			let blank = YUVSlices::new((&gray, chroma, chroma), (w, h), (w, w / 2, w / 2));
			self.encoder
				.encode(&blank)
				.map_err(|e| Error::codec(anyhow::anyhow!("openh264 initialize: {e}")))?;
			if let Some(bitrate) = pending_bitrate {
				self.apply_bitrate(bitrate)?;
			}
			self.configure_buffer()?;
			self.measure(&yuv, &blank)?;
			self.state = State::Started;
		}

		// The request survives a frame rate control skips, so no cut needs carrying
		// here: openh264 skips only P frames before coding, keeps the request
		// (`bEncCurFrmAsIdrFlag`) until it codes an IDR, and re-requests one for
		// the next frame when it discards a coded IDR to hold the rate.
		if cut {
			self.encoder.force_intra_frame();
		}

		let bitstream = self
			.encoder
			.encode(&yuv)
			.map_err(|e| Error::codec(anyhow::anyhow!("openh264 encode: {e}")))?;

		// One Annex-B access unit per frame (low-delay, no B-frames). A skipped
		// frame yields an empty bitstream.
		let bytes = bitstream.to_vec();
		let keyframe = bitstream.frame_type() == FrameType::IDR;

		// One access unit out per frame in, so it carries that frame's timestamp.
		if !bytes.is_empty() {
			self.ready
				.push_back(Encoded::new(frame.timestamp, Bytes::from(bytes), keyframe));
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// Low-delay: nothing is buffered, so there's nothing to flush.
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		match &mut self.state {
			// Nothing to set it on yet: defer to the first frame, which goes out
			// at this rate.
			State::Unstarted {
				max_bitrate,
				pending_bitrate,
			} => {
				// The wrapper sets iMaxSpatialBitrate to the opening rate. Reject
				// invalid targets here so they cannot poison every startup attempt.
				if bitrate == 0 || bitrate > *max_bitrate {
					return Err(Error::UnsupportedConfig(format!(
						"openh264 bitrate {bitrate} outside 1..={max_bitrate}"
					)));
				}
				*pending_bitrate = Some(bitrate);
				Ok(())
			}
			State::Started => self.apply_bitrate(bitrate),
		}
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		self.applied.clone()
	}
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::super::super::encoder::Backend as Choice;
	use super::*;
	use crate::encode::Qp;
	use crate::frame::{I420, Surface};

	fn config() -> Config {
		Config {
			backend: Choice::Software,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		}
	}

	/// A mid-gray frame at an arbitrary time; these tests only exercise the rate
	/// controls, so the timestamp is never read back.
	fn gray() -> Frame {
		let size = crate::Size::new(320, 240);
		let i420 = I420::new(size, vec![0x80u8; I420::len(size).unwrap()]).unwrap();
		Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::I420(i420))
	}

	/// A gradient under light grain: detail a coarser quantizer drops, so its
	/// coded size follows the rate.
	fn grain() -> Frame {
		let size = crate::Size::new(320, 240);
		let mut seed = 0x2545_f491_u32;
		let bytes = (0..I420::len(size).unwrap())
			.map(|index| {
				seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
				let ramp = (index % 320) as u32 * 160 / 320 + 48;
				(ramp + (seed >> 28)) as u8
			})
			.collect();
		let i420 = I420::new(size, bytes).unwrap();
		Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::I420(i420))
	}

	/// Each preset reaches the codec as its complexity mode, read back off the
	/// live encoder, and the report names the preset whose controls it got.
	#[test]
	fn a_preset_reaches_the_codec() {
		for (preset, complexity, applied) in [
			(Preset::LowLatency, LOW_COMPLEXITY, Preset::LowLatency),
			(Preset::Balanced, MEDIUM_COMPLEXITY, Preset::Balanced),
			// High complexity codes the same stream as Medium, so Quality reports what it got.
			(Preset::Quality, MEDIUM_COMPLEXITY, Preset::Balanced),
		] {
			let mut enc = Openh264::new(&Config { preset, ..config() }).unwrap();
			enc.encode_all(&gray(), true).unwrap();
			assert_eq!(enc.read_complexity(), complexity, "{preset:?}");
			assert_eq!(enc.applied().preset, Some(applied), "{preset:?}");
		}
	}

	/// The rate reaches the encoder, verified by reading it back rather than by
	/// trusting our own bookkeeping.
	#[test]
	fn set_bitrate_reaches_the_encoder() {
		let mut enc = Openh264::new(&config()).unwrap();
		enc.encode_all(&gray(), true).unwrap();

		let lower = config().resolved_bitrate().as_bps() / 2;
		enc.set_bitrate(lower).unwrap();
		assert_eq!(enc.read_bitrate(), lower as i64);
	}

	/// openh264 rejects a target above the rate it was opened with
	/// (`cmInitParaError`), which is why the rate control policy's ceiling is the
	/// encoder's own opening bitrate. Pinned here so a future policy change that
	/// lets the target climb past it fails loudly rather than at runtime.
	#[test]
	fn set_bitrate_above_the_opening_rate_is_rejected() {
		let mut enc = Openh264::new(&config()).unwrap();
		enc.encode_all(&gray(), true).unwrap();

		let higher = config().resolved_bitrate().as_bps() * 4;
		assert!(enc.set_bitrate(higher).is_err());
	}

	/// The policy's ceiling is exactly the opening rate, so full recovery sets
	/// that value back. It sits one step from the rate openh264 rejects above,
	/// so pin that the boundary itself is allowed.
	#[test]
	fn set_bitrate_at_the_opening_rate_is_accepted() {
		let mut enc = Openh264::new(&config()).unwrap();
		enc.encode_all(&gray(), true).unwrap();
		let opened = config().resolved_bitrate().as_bps();

		enc.set_bitrate(opened / 2).unwrap();
		enc.set_bitrate(opened).unwrap();
		assert_eq!(enc.read_bitrate(), opened as i64);
	}

	#[test]
	fn an_invalid_rate_cannot_poison_startup() {
		let mut enc = Openh264::new(&config()).unwrap();
		let opened = config().resolved_bitrate().as_bps();
		enc.set_bitrate(opened / 2).unwrap();
		assert!(enc.set_bitrate(opened * 2).is_err());
		assert!(enc.set_bitrate(0).is_err());
		assert_eq!(enc.encode_all(&gray(), true).unwrap().len(), 1);
		assert_eq!(enc.read_bitrate(), (opened / 2) as i64);
	}

	/// Regression: a rate set before the first frame is deferred, and a later
	/// live set must supersede it. Leaving the deferred value queued lets it
	/// resurrect on the next encode and silently clobber the newer rate, leaving
	/// the encoder at a bitrate nobody asked for while `Encoder::bitrate()`
	/// reports the newer one.
	#[test]
	fn a_live_set_supersedes_a_deferred_one() {
		let mut enc = Openh264::new(&config()).unwrap();
		let opened = config().resolved_bitrate().as_bps();

		// Deferred: the encoder doesn't exist yet.
		enc.set_bitrate(opened / 2).unwrap();
		enc.encode_all(&gray(), true).unwrap();

		// Live: this is the rate the caller last asked for.
		enc.set_bitrate(opened / 4).unwrap();
		enc.encode_all(&gray(), false).unwrap();

		assert_eq!(enc.read_bitrate(), (opened / 4) as i64, "the deferred rate resurrected");
	}

	/// A rate set before the first frame sizes the opening keyframe and never
	/// drops it under either `FrameDrops` policy, even for fresh noise.
	#[test]
	fn a_rate_set_before_the_first_frame_sizes_the_opening_keyframe() {
		let opened = config().resolved_bitrate().as_bps();
		for frame_drops in [FrameDrops::Allowed, FrameDrops::Never] {
			let cfg = Config {
				frame_drops,
				..config()
			};
			let keyframe = |rate: Option<u64>, frame: &Frame| {
				let mut enc = Openh264::new(&cfg).unwrap();
				if let Some(rate) = rate {
					enc.set_bitrate(rate).unwrap();
				}
				let units = enc.encode_all(frame, false).unwrap();
				assert_eq!(units.len(), 1, "{frame_drops:?} rate={rate:?}");
				assert!(units[0].keyframe, "{frame_drops:?} rate={rate:?}");
				if let Some(rate) = rate {
					assert_eq!(enc.read_bitrate(), rate as i64, "{frame_drops:?}");
				}
				units[0].payload.len()
			};

			let frame = grain();
			let full = keyframe(None, &frame);
			let low = keyframe(Some(opened / 8), &frame);
			assert!(
				low * 2 < full,
				"{frame_drops:?}: {low} bytes at an eighth of the rate, {full} at the opening rate"
			);

			// A lowered start should emit as many P frames as a clean start at
			// that rate, and still allow raising back to the opening rate.
			let mut baseline = Openh264::new(&Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(opened / 8)),
				..cfg.clone()
			})
			.unwrap();
			let base_first = baseline.encode_all(&frame, false).unwrap();
			let base_emitted: usize = (1..=10u64)
				.map(|i| {
					let p_frame = Frame {
						timestamp: moq_net::Timestamp::from_micros(i * 33_333).unwrap(),
						..grain()
					};
					baseline.encode_all(&p_frame, false).unwrap().len()
				})
				.sum();

			let mut enc = Openh264::new(&cfg).unwrap();
			enc.set_bitrate(opened / 8).unwrap();
			let first = enc.encode_all(&frame, false).unwrap();
			assert_eq!(first.len(), 1, "{frame_drops:?}: opening frame");
			assert!(first[0].keyframe, "{frame_drops:?}: opening keyframe");
			assert_eq!(
				first[0].payload.len(),
				base_first[0].payload.len(),
				"{frame_drops:?}: opening keyframe size diverged from clean start"
			);
			let mut emitted = 0usize;
			for i in 1..=10u64 {
				let p_frame = Frame {
					timestamp: moq_net::Timestamp::from_micros(i * 33_333).unwrap(),
					..grain()
				};
				emitted += enc.encode_all(&p_frame, false).unwrap().len();
			}
			assert_eq!(
				emitted, base_emitted,
				"{frame_drops:?}: P frame count diverged after a lowered start ({emitted}/10 vs baseline {base_emitted}/10)"
			);
			enc.set_bitrate(opened).unwrap();
			assert_eq!(
				enc.read_bitrate(),
				opened as i64,
				"{frame_drops:?}: raise back to opening"
			);

			// Extreme drop on high-entropy noise: the opening IDR still
			// emits even when it overshoots the lowered target by a wide margin.
			let size = crate::Size::new(320, 240);
			let mut noise = 0x2545_f491_4f6c_dd1du64;
			let pixels = (0..I420::len(size).unwrap())
				.map(|_| {
					noise ^= noise << 13;
					noise ^= noise >> 7;
					noise ^= noise << 17;
					noise as u8
				})
				.collect();
			let noisy = Frame::new(
				moq_net::Timestamp::from_micros(0).unwrap(),
				Surface::I420(I420::new(size, pixels).unwrap()),
			);
			let tiny = keyframe(Some(50_000), &noisy);
			assert!(tiny > 0, "{frame_drops:?}: empty keyframe under tight cap");
		}
	}

	/// A calm scene spends well under a generous cap, held there by the quantizer
	/// floor rather than the rate (without it, the same scene spent 1.05 Mbit/s);
	/// a busy one is held to a tight cap on average. Its single seconds overshoot
	/// by a fifth or more, the floor or not: openh264 holds a rate by skipping
	/// frames, in bursts of about three seconds, so the average spans several. One
	/// opening keyframe, so the seconds measured are rate control's alone.
	#[test]
	fn quality_under_a_cap() {
		use super::super::test_util::{Scene, spend, spend_for};

		let at = |bps: u64| Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
			join: std::time::Duration::from_secs(60),
			..config()
		};
		let calm = spend(&at(4_000_000), Scene::Calm, None).unwrap();
		assert!(calm.mean < 800_000, "a calm scene filled the cap: {calm:?}");

		let busy = spend_for(10, &at(500_000), Scene::Busy, None).unwrap();
		assert!(
			(400_000..520_000).contains(&busy.mean),
			"a busy scene missed the cap: {busy:?}"
		);
	}

	/// The configured bounds reach the codec, read back off the live encoder:
	/// unset keeps 22-51, a floor below the codec's own 12 lands on 12 without
	/// openh264's default range lowering the ceiling, and a ceiling below the
	/// default floor pulls the floor down with it.
	#[test]
	fn the_qp_bounds_reach_the_codec() {
		for (qp, expected) in [
			(Qp::default(), (22, 51)),
			(Qp::default().with_min(0), (12, 51)),
			(Qp::default().with_min(30), (30, 51)),
			(Qp::default().with_max(34), (22, 34)),
			(Qp::default().with_max(16), (16, 16)),
			(Qp::default().with_min(26).with_max(30), (26, 30)),
			(Qp::default().with_max(12), (12, 12)),
		] {
			let mut enc = Openh264::new(&Config { qp, ..config() }).unwrap();
			enc.encode_all(&gray(), true).unwrap();
			assert_eq!(enc.read_qp(), expected, "{qp:?}");
			let (min, max) = expected;
			assert!(enc.applied().controls.contains(&format!("QP {min}-{max}")), "{qp:?}");
		}
	}

	/// A ceiling finer than openh264 codes is refused at open rather than raised
	/// to 12, which would code coarser than the caller allowed.
	#[test]
	fn a_ceiling_below_the_codec_floor_is_refused() {
		for qp in [Qp::default().with_max(11), Qp::default().with_min(0).with_max(0)] {
			let err = Openh264::new(&Config { qp, ..config() }).err().expect("refused");
			assert!(matches!(err, Error::UnsupportedConfig(_)), "{qp:?}: {err:?}");
		}
	}

	/// The frame-drop setting reaches the codec as its skip flag, read back off the
	/// live encoder, and the report states it.
	#[test]
	fn frame_drops_reach_the_codec() {
		for (frame_drops, skip) in [(FrameDrops::Allowed, true), (FrameDrops::Never, false)] {
			let mut enc = Openh264::new(&Config {
				frame_drops,
				..config()
			})
			.unwrap();
			enc.encode_all(&gray(), true).unwrap();
			assert_eq!(enc.read_params().unwrap().bEnableFrameSkip, skip, "{frame_drops:?}");
			assert_eq!(enc.applied().frame_drops, frame_drops);
			assert_eq!(
				enc.applied().controls.contains("no frame skipping"),
				!skip,
				"{frame_drops:?}"
			);
		}
	}

	#[test]
	fn noisy_frames_at_high_bitrate() {
		use super::super::test_util::noise_units;

		for bitrate in [1_000_000, 4_000_000] {
			for frame_drops in [FrameDrops::Allowed, FrameDrops::Never] {
				let config = Config {
					bitrate: Some(moq_net::bandwidth::Rate::from_bps(bitrate)),
					frame_drops,
					..config()
				};
				let (fed, units) = noise_units(&config, 30).unwrap();
				assert_eq!(units.first(), fed.first());
				if frame_drops == FrameDrops::Never {
					assert_eq!(units, fed);
				}
			}
		}
	}

	/// Under a cap far below what fresh noise costs, openh264 skips frames to
	/// hold it, and with drops ruled out every frame still comes out, stamped
	/// with its own timestamp.
	#[test]
	fn with_frame_drops_ruled_out_every_frame_comes_out() {
		use super::super::test_util::noise_units;

		let at = |frame_drops| Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(50_000)),
			frame_drops,
			..config()
		};
		let (fed, allowed) = noise_units(&at(FrameDrops::Allowed), 30).unwrap();
		assert!(allowed.len() < fed.len(), "nothing skipped to hold the cap");
		let (fed, never) = noise_units(&at(FrameDrops::Never), 30).unwrap();
		assert_eq!(never, fed, "a frame dropped with drops ruled out");
	}

	/// A cut on a frame rate control would skip still opens a group: the first
	/// access unit at or after it is an IDR, as `Backend::encode` promises.
	#[test]
	fn a_cut_on_a_skipped_frame_still_opens_a_group() {
		let config = Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(200_000)),
			..config()
		};
		let size = crate::Size::new(config.width, config.height);
		let mut noise = 0x2545_f491_4f6c_dd1du64;
		let frames: Vec<Frame> = (0..30u64)
			.map(|index| {
				let pixels = (0..I420::len(size).unwrap())
					.map(|_| {
						noise ^= noise << 13;
						noise ^= noise >> 7;
						noise ^= noise << 17;
						noise as u8
					})
					.collect();
				let timestamp = moq_net::Timestamp::from_micros(index * 33_333).unwrap();
				Frame::new(timestamp, Surface::I420(I420::new(size, pixels).unwrap()))
			})
			.collect();
		// openh264 is deterministic, so a run without cuts finds the frames it
		// skips once a delta frame has gone out.
		let mut enc = Openh264::new(&config).unwrap();
		let coded: Vec<bool> = frames
			.iter()
			.map(|frame| !enc.encode_all(frame, false).unwrap().is_empty())
			.collect();
		let skipped: Vec<usize> = (1..coded.len())
			.filter(|&index| !coded[index] && coded[..index].iter().filter(|&&c| c).count() > 1)
			.collect();
		assert!(!skipped.is_empty(), "nothing skipped to hold the cap: {coded:?}");

		for cut in skipped {
			let mut enc = Openh264::new(&config).unwrap();
			let mut units = Vec::new();
			for (index, frame) in frames.iter().enumerate() {
				let out = enc.encode_all(frame, index == cut).unwrap();
				if index >= cut {
					units.extend(out);
				}
			}
			let next = units.first().expect("nothing came out after the cut");
			assert!(next.keyframe, "the cut on frame {cut} was lost");
		}
	}

	/// Without the floor, a calm scene buys a finer quantizer with more of a
	/// generous cap; with it, the scene spends less, under a ceiling as well.
	#[test]
	fn lowering_the_qp_floor_spends_more_on_a_calm_scene() {
		use super::super::test_util::{Scene, spend};

		let at = |qp| Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(4_000_000)),
			join: std::time::Duration::from_secs(10),
			qp,
			..config()
		};
		for max in [None, Some(40)] {
			let floored = spend(&at(Qp::default().with_max(max)), Scene::Calm, None).unwrap();
			let unfloored = spend(&at(Qp::default().with_min(0).with_max(max)), Scene::Calm, None).unwrap();
			assert!(
				unfloored.mean > floored.mean * 3 / 2,
				"ceiling {max:?}: no floor {unfloored:?} against the default {floored:?}"
			);
		}
	}

	/// The SPS states the color space, so a decoder never falls back to guessing
	/// it from the frame height, and it states the space the pixels were actually
	/// converted into. Read back out of the bitstream, not off our own config.
	#[test]
	fn the_sps_declares_the_color_space() {
		use super::super::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, declared_color};
		use crate::{Color, Size};

		for (size, described) in [
			(Size::new(640, 480), BT601_DESCRIBED),
			(Size::new(1920, 1080), BT709_DESCRIBED),
		] {
			let config = Config {
				backend: Choice::Software,
				..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
			};
			let mut enc = Openh264::new(&config).unwrap();

			// Saturated red: the color the two matrices disagree most about, so a
			// mislabeled stream is a visible bug rather than a rounding difference.
			let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
			let surface = Surface::rgba(&rgba, size).unwrap();
			let frame = Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), surface);

			let encoded = enc.encode_all(&frame, true).unwrap();
			let encoded = encoded.first().expect("a keyframe");
			let annexb = &encoded.payload;

			assert_eq!(declared_color(annexb), Some(described), "{size} SPS color description");

			// The label has to match the pixels: same source of truth on both sides.
			let i420 = frame.surface.to_i420().unwrap();
			assert_eq!(i420.color(), Some(Color::infer(size)), "{size} converted pixels");
		}
	}

	/// Every keyframe is flagged, the GOP cadence's as well as a forced one, and
	/// the flag agrees with the bitstream.
	#[test]
	fn keyframes_are_flagged_on_the_cadence_and_on_a_cut() {
		let config = Config {
			join: std::time::Duration::from_secs(1),
			..config()
		};
		let mut enc = Openh264::new(&config).unwrap();

		let mut keyframes = Vec::new();
		for index in 0..50u64 {
			let frame = Frame {
				timestamp: moq_net::Timestamp::from_micros(index * 33_333).unwrap(),
				..gray()
			};
			for unit in enc.encode_all(&frame, index == 45).unwrap() {
				assert_eq!(
					unit.keyframe,
					super::super::keyframe_unit(crate::encode::Codec::H264, &unit.payload),
					"frame {index}"
				);
				if unit.keyframe {
					keyframes.push(index);
				}
			}
		}
		assert_eq!(keyframes, vec![0, 30, 45], "the opening, cadence, and forced keyframes");
	}
}

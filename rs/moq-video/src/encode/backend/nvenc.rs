//! Hardware H.264 / H.265 backend via NVIDIA NVENC (`kodecs-nvenc` + cudarc).
//!
//! Linux only, always-on (cfg-gated). The NVENC API lives in the driver
//! (`libnvidia-encode.so`) and cudarc loads CUDA dynamically, so this is not a
//! build-time dependency on the CUDA toolkit. NVENC emits Annex-B with in-band
//! parameter sets (SPS/PPS for H.264, VPS/SPS/PPS for H.265), matching the
//! inline avc3 / hev1 mode directly. The codec is chosen by [`Config::codec`];
//! only the codec GUID differs, the preset / GOP / rate-control setup is shared.
//! [`Config::preset`] picks the NVENC preset (P1, P4, or P7); see [`nvenc_preset`].
//! Rate control is a constant quality target under the cap ([`target_quality`]),
//! bounded by the minimum and maximum QP when [`Config::qp`] sets them.
//!
//! Three hardware details this backend gets right (all verified on a Linux +
//! NVIDIA box, see the tests below):
//!   1. A forced keyframe uses the `FORCEIDR` picture flag, not `pictureType`.
//!      Picture-type decision stays on (the low-latency presets are tuned for
//!      it), which makes NVENC ignore `pictureType`; `FORCEIDR` still applies and
//!      is how [`Nvenc::encode`] turns `cut` into an out-of-cadence IDR.
//!   2. `repeatSPSPPS` is set so every IDR (not just the first) carries in-band
//!      SPS/PPS (plus VPS for HEVC), which a mid-stream subscriber's avc3 / hev1
//!      importer needs to start decoding at any keyframe.
//!   3. The input frame is copied row by row at NVENC's chosen buffer pitch. The
//!      pitch is aligned (e.g. 512 for a 320-wide buffer) and usually exceeds the
//!      width, so a flat copy would shear the image; [`Nvenc::encode`] writes
//!      each plane pitched, which works for any (even) width.
//!
//! The session's input format is NV12 (NVENC's native layout). A CPU I420 frame
//! is interleaved into an NVENC input buffer; a CUDA frame ([`Surface::Cuda`],
//! NVDEC output, already NV12) is copied, or scaled on the GPU when resizing,
//! into the session's own [`cuda::Target`], so the NVDEC -> NVENC
//! transcode path never touches the CPU. The target, the input buffer, and the
//! output bitstream are each created and registered once per session: those
//! calls take the driver's per-GPU lock, which every session in every process
//! on the device contends for, so per frame they cap the whole GPU.
//!
//! The hardware sets a floor on the picture: a session narrower than the
//! driver's minimum is refused at open (145x49 in H.264 and 129x33 in H.265 on an
//! RTX 3070 Ti, from `NV_ENC_CAPS_WIDTH_MIN` and `NV_ENC_CAPS_HEIGHT_MIN`, which
//! `kodecs-nvenc` cannot query, so the error does not name them), so the bottom
//! rung of a rendition ladder can be too small for NVENC even though the GPU
//! conversion and resize handle it.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;

use bytes::Bytes;
use cudarc::driver::CudaContext;
use kodecs_nvenc::sys::nvEncodeAPI::{
	GUID, NV_ENC_BUFFER_FORMAT, NV_ENC_CODEC_H264_GUID, NV_ENC_CODEC_HEVC_GUID, NV_ENC_INPUT_RESOURCE_TYPE,
	NV_ENC_PARAMS_RC_MODE, NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P4_GUID, NV_ENC_PRESET_P7_GUID, NV_ENC_QP,
	NV_ENC_TUNING_INFO, NV_ENC_VUI_COLOR_PRIMARIES, NV_ENC_VUI_MATRIX_COEFFS, NV_ENC_VUI_TRANSFER_CHARACTERISTIC,
	NV_ENC_VUI_VIDEO_FORMAT,
};
use kodecs_nvenc::{Bitstream, Buffer, Encoder, EncoderInitParams, RegisteredResource, Session};

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Preset, Qp};
use super::{Backend, Encoded, keyframe_unit};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::frame::{Surface, cuda, interleave_uv, vulkan};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "nvenc";

/// The NVENC codec GUID for a requested [`Codec`]. The presets, GOP, and rate
/// control are codec-agnostic, so this is the only codec-dependent input.
fn codec_guid(codec: Codec) -> Result<GUID, Error> {
	match codec {
		Codec::H264 => Ok(NV_ENC_CODEC_H264_GUID),
		Codec::H265 => Ok(NV_ENC_CODEC_HEVC_GUID),
		Codec::Av1 => Err(super::refuse_codec(NAME, codec)),
	}
}

/// The NVENC preset for each [`Preset`], all under low-latency tuning.
///
/// Measured on an RTX 3070 Ti (see `examples/encode-presets.rs`): P1 to P7 moves
/// 720p H.264 from 1.6 to 3.3 ms of encode per frame for about 0.1 dB of PSNR at
/// a matched bitrate, and every preset emits each frame's packet before the
/// next is submitted. Ultra-low-latency tuning was no faster and lost 0.6 dB;
/// high-quality tuning coded the same stream at P4 and failed to encode at P7.
fn nvenc_preset(preset: Preset) -> (GUID, &'static str) {
	match preset {
		Preset::LowLatency => (NV_ENC_PRESET_P1_GUID, "p1"),
		Preset::Balanced => (NV_ENC_PRESET_P4_GUID, "p4"),
		Preset::Quality => (NV_ENC_PRESET_P7_GUID, "p7"),
	}
}

/// The constant-quality level (NVENC's CQ, on the QP scale) for each codec: the
/// coarsest that kept a 720p30 talking head at VMAF 95, the usual mark for
/// transparent, on an RTX 3070 Ti. H.264 under a 4 Mbit/s cap: 95.5 at 1.4
/// Mbit/s against CBR's 96.7 at 3.5, and 31 fell to 94.9. H.265 under 2.8 Mbit/s:
/// 95.2 at 1.3 against CBR's 96.0 at 2.5, and 32 fell to 94.9.
fn target_quality(codec: Codec) -> u8 {
	match codec {
		Codec::H264 => 30,
		Codec::H265 => 31,
		Codec::Av1 => unreachable!("refused at open"),
	}
}

/// The same quantizer for every frame type.
fn frame_qp(qp: u8) -> NV_ENC_QP {
	let qp = u32::from(qp);
	NV_ENC_QP {
		qpInterP: qp,
		qpInterB: qp,
		qpIntra: qp,
	}
}

/// How [`Applied`] names the bounds `qp` sets around the target quality, empty
/// when it sets none.
fn qp_bounds(qp: Qp) -> String {
	match (qp.min, qp.max) {
		(Some(min), Some(max)) => format!(" within QP {min}-{max}"),
		(Some(min), None) => format!(" within QP {min}-{}", Qp::LIMIT),
		(None, Some(max)) => format!(" within QP 0-{max}"),
		(None, None) => String::new(),
	}
}

/// The VBV in frames at the peak. Two or fewer and NVENC drops the target
/// quality for its single-frame low-delay rate control, spending the cap on a
/// still picture as CBR does; three keeps the quality, held every second of a
/// high-motion clip to the cap, and bounded a periodic IDR near three frames.
const VBV_FRAMES: u32 = 3;

pub(crate) struct Nvenc {
	session: Session,
	/// Where CUDA frames are scaled for encoding, created by the first one.
	target: Option<Target>,
	/// Where CPU frames are written, created by the first one.
	input: Option<Buffer>,
	/// The output of every encode, which completes before the next begins.
	output: Option<Bitstream>,
	applied: Applied,
	// Keep the CUDA context alive for as long as the session uses it.
	cuda: Arc<CudaContext>,
	timestamp: u64,
	codec: Codec,
	size: crate::Size,
	converter: Option<cuda::Converter>,
	/// Only CUDA input needs a resize capability check. Probes feed exact-size CPU frames.
	scaler: cuda::Scaler,
	ready: VecDeque<Encoded>,
}

/// The session's CUDA input: one buffer every CUDA frame is copied or scaled into,
/// registered with the session once and mapped for each encode.
struct Target {
	buffer: cuda::Target,
	resource: RegisteredResource<cuda::Frame>,
}

impl Target {
	fn new(session: &Session, ctx: &Arc<CudaContext>, size: crate::Size) -> Result<Self, Error> {
		let buffer = cuda::Target::new(ctx, size)?;
		let frame = buffer.frame().clone();
		// SAFETY: the registration owns a clone of the frame, which keeps the
		// allocation addressed by the pointer alive until it is unregistered.
		let resource = unsafe {
			session.register_generic_resource(
				frame.clone(),
				NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
				frame.device_ptr() as *mut std::ffi::c_void,
				frame.pitch,
				frame.height,
			)
		}
		.map_err(|e| Error::codec(anyhow::anyhow!("NVENC register CUDA input: {e}")))?;
		Ok(Self { buffer, resource })
	}
}

impl Nvenc {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let codec_guid = codec_guid(config.codec)?;
		Encoder::load().map_err(|error| Error::codec(anyhow::anyhow!("NVENC unavailable: {error}")))?;

		// cudarc still panics while loading a missing CUDA driver. Probe it before
		// creating the context so automatic codec selection can fall through.
		if !cuda_driver_present() {
			return Err(Error::codec(anyhow::anyhow!(
				"CUDA driver library not found (libcuda); NVENC unavailable"
			)));
		}

		// cudarc 0.19's DriverError is Debug-only (no Display), so format with `{e:?}`.
		let cuda = input_context(config.input, &config.device)?;
		let encoder = Encoder::initialize_with_cuda(cuda.clone())
			.map_err(|e| Error::codec(anyhow::anyhow!("NVENC init: {e}")))?;

		// Start from the preset, then set rate control and GOP.
		let (preset_guid, label) = nvenc_preset(config.preset);
		let tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY;
		let mut preset = encoder
			.get_preset_config(codec_guid, preset_guid, tuning)
			.map_err(|e| Error::codec(anyhow::anyhow!("NVENC preset config: {e}")))?;

		let cfg = &mut preset.presetCfg;
		let interval = config.keyframe_interval();
		cfg.gopLength = interval;
		cfg.frameIntervalP = 1; // no B-frames
		// Constant quality under a peak: VBR with no average, so the target quality
		// alone decides what a frame spends until the peak, the cap, binds. Every
		// NVENC generation has VBR, so there is no CBR fallback to choose.
		let cap = config.resolved_bitrate().as_bps().min(u32::MAX as u64) as u32;
		cfg.rcParams.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_VBR;
		cfg.rcParams.averageBitRate = 0;
		cfg.rcParams.maxBitRate = cap;
		cfg.rcParams.targetQuality = target_quality(config.codec);
		// A VBV of a few frames, not the preset's second of bitrate: CBR spent
		// that second on every IDR, a 720p keyframe at 20+ frames' worth of bits
		// (see `nvenc_h264_idr_burst_is_bounded`), which the wire, the decoder, and
		// a one-frame jitter buffer all pay for once per GOP as a visible hitch.
		// `reconfigure` keeps the buffer the same number of frames as the peak
		// moves.
		let vbv = (u64::from(cap) * u64::from(VBV_FRAMES) / u64::from(config.framerate.rounded().max(1)))
			.min(u64::from(u32::MAX)) as u32;
		cfg.rcParams.vbvBufferSize = vbv;
		cfg.rcParams.vbvInitialDelay = vbv;
		// Bounds around the target quality, the same for every frame type. The
		// session keeps them across `reconfigure`, which moves only the peak.
		let bounds = qp_bounds(config.qp);
		if let Some(min) = config.qp.min {
			cfg.rcParams.set_enableMinQP(1);
			cfg.rcParams.minQP = frame_qp(min.min(Qp::LIMIT));
		}
		if let Some(max) = config.qp.max {
			cfg.rcParams.set_enableMaxQP(1);
			cfg.rcParams.maxQP = frame_qp(max.min(Qp::LIMIT));
		}

		// Two codec-specific knobs the importer relies on, verified on hardware:
		//   - repeatSPSPPS: emit the parameter sets in-band ahead of *every* IDR,
		//     not just the first. A moq subscriber can join at any keyframe and the
		//     avc3 / hev1 importer reads SPS/PPS (plus VPS for HEVC) from each one;
		//     without this NVENC sends them once and later keyframes are
		//     undecodable for late joiners.
		//   - idrPeriod == gopLength: make every periodic I-frame an IDR (a clean
		//     random-access point), so each GOP boundary is joinable.

		// State the color space in the SPS so a decoder doesn't fall back to
		// guessing it from the frame height. The SDR curve goes out as BT.709 (1)
		// whatever the matrix, as every backend emits it; see `Color::code_points`.
		let color = config.resolved_color();
		let primaries = match color.primaries {
			Primaries::Smpte170m => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_SMPTE170M,
			Primaries::Bt470bg => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT470BG,
			Primaries::Bt709 => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709,
			Primaries::Bt2020 => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT2020,
		};
		let transfer = match color.transfer {
			Transfer::Bt709 => NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709,
			Transfer::Pq => NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SMPTE2084,
			Transfer::Hlg => NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_ARIB_STD_B67,
		};
		let matrix = match color.matrix {
			Matrix::Bt601 => NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_SMPTE170M,
			Matrix::Bt709 => NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709,
			Matrix::Bt2020 => NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL,
		};

		// SAFETY: the preset config's codec union was initialized by
		// `get_preset_config` for `codec_guid`, so we write the matching arm.
		unsafe {
			// The two codecs' VUI structs are distinct types with identical fields,
			// so the assignments are written per-arm rather than shared.
			match config.codec {
				Codec::H264 => {
					cfg.encodeCodecConfig.h264Config.set_repeatSPSPPS(1);
					cfg.encodeCodecConfig.h264Config.idrPeriod = interval;

					let vui = &mut cfg.encodeCodecConfig.h264Config.h264VUIParameters;
					vui.videoSignalTypePresentFlag = 1;
					vui.videoFormat = NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
					vui.videoFullRangeFlag = u32::from(color.range == Range::Full);
					vui.colourDescriptionPresentFlag = 1;
					vui.colourPrimaries = primaries;
					vui.transferCharacteristics = transfer;
					vui.colourMatrix = matrix;
					// State that pictures leave in decode order. Without it a decoder sizes its
					// reorder buffer from the level, and Chrome's holds pictures for most of a GOP.
					vui.bitstreamRestrictionFlag = 1;
				}
				Codec::H265 => {
					cfg.encodeCodecConfig.hevcConfig.set_repeatSPSPPS(1);
					cfg.encodeCodecConfig.hevcConfig.idrPeriod = interval;

					let vui = &mut cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters;
					vui.videoSignalTypePresentFlag = 1;
					vui.videoFormat = NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
					vui.videoFullRangeFlag = u32::from(color.range == Range::Full);
					vui.colourDescriptionPresentFlag = 1;
					vui.colourPrimaries = primaries;
					vui.transferCharacteristics = transfer;
					vui.colourMatrix = matrix;
				}
				Codec::Av1 => unreachable!("refused at open"),
			}
		}

		let mut init = EncoderInitParams::new(codec_guid, config.width, config.height);
		// Picture-type decision on: NVENC owns the P/IDR structure and inserts an
		// IDR every `gopLength`. The low-latency presets are tuned for this mode;
		// driving picture types by hand (PTD off) misbehaves on these presets.
		init.preset_guid(preset_guid)
			.tuning_info(tuning)
			.framerate(config.framerate.numerator(), config.framerate.denominator())
			.enable_picture_type_decision();
		// SAFETY: this preset-derived config contains no borrowed extension
		// pointers and is moved into the session.
		unsafe { init.encode_config(*cfg) };

		// NV12 is NVENC's native input layout and what NVDEC emits, so a CUDA
		// frame registers directly; the CPU path interleaves I420 chroma on write.
		let session = encoder
			.start_session(NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12, init)
			.map_err(|e| Error::codec(anyhow::anyhow!("NVENC start session: {e}")))?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			width = config.width,
			height = config.height,
			"opened encoder"
		);
		Ok(Box::new(Self {
			session,
			// Every control above is checked, so a session that started has them all.
			// NVENC's rate control has no frame skip: under VBV pressure it raises the
			// quantizer, and every picture still yields a bitstream.
			applied: Applied::new(
				config.preset,
				format!(
					"{label}, low-latency tuning, no B-frames, CQ {}{bounds} under the cap, {VBV_FRAMES}-frame VBV, no frame skipping",
					target_quality(config.codec)
				),
			)
			.with_frame_drops(FrameDrops::Never),
			converter: config
				.input
				.map(|_| cuda::Converter::new(cuda.ordinal(), config.resolved_color(), NonZeroUsize::new(8).unwrap()))
				.transpose()?,
			scaler: cuda::Scaler::default(),
			target: None,
			input: None,
			output: None,
			size: config.size(),
			ready: VecDeque::new(),
			cuda,
			timestamp: 0,
			codec: config.codec,
		}))
	}
}

impl Backend for Nvenc {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		// The published image shares its full-size conversion across renditions,
		// so capture converts only once for each declared color space and never
		// downloads its pixels; each encoder then copies or scales it into its own target.
		let converted;
		let gpu = match &frame.surface {
			Surface::Vulkan(image) => {
				let converter = self.converter.as_ref().ok_or_else(|| {
					Error::Unsupported(format!(
						"NVENC was not opened for external Vulkan {}",
						image.image().device
					))
				})?;
				converted = image.converted(converter.color(), || {
					// Read before reserving: an exhausted pool must still signal the
					// producer's timeline, or the unread frame loses its slot.
					converter.import(image)?;
					converter
						.reserve()
						.ok_or_else(|| Error::Unsupported("CUDA conversion pool exhausted".into()))?
						.convert(image)
				})?;
				Some(&converted)
			}
			Surface::Cuda(cuda) => Some(cuda),
			_ => None,
		};

		let output = match self.output.take() {
			Some(output) => output,
			None => self
				.session
				.create_output_bitstream()
				.map_err(|e| Error::codec(anyhow::anyhow!("NVENC output bitstream: {e}")))?,
		};

		let params = kodecs_nvenc::EncodePictureParams {
			input_timestamp: self.timestamp,
			force_idr: cut,
		};
		self.timestamp += 1;

		// Each arm drains the output *before* releasing its input (the mapped
		// resource / input buffer): the synchronous bitstream lock is what
		// guarantees NVENC is done reading the input, so releasing the input
		// first would race the encoder.
		let data = if let Some(gpu) = gpu {
			// Held locally and put back only after a clean encode: NVENC may
			// still read a target whose completion or unmap failed, so any failure
			// drops it instead and it is never written again (such a registration
			// leaks its allocation rather than free it). The next frame gets a new
			// target.
			let mut target = match self.target.take() {
				Some(target) => target,
				None => Target::new(&self.session, &self.cuda, self.size)?,
			};
			// Written only while unmapped, and finished before mapping: NVENC
			// orders only against the default stream, which the target avoids.
			target.buffer.fill(gpu)?;
			let mapped = target
				.resource
				.map()
				.map_err(|e| Error::codec(anyhow::anyhow!("NVENC map CUDA input: {e}")))?;
			let submission = match self.session.encode_picture(mapped, output, params) {
				Ok(Some(submission)) => submission,
				// Only lookahead or B-frames make the driver hold a picture, and this session
				// enables neither; the session refuses every later picture, so fail it.
				Ok(None) => return Err(Error::codec(anyhow::anyhow!("NVENC held a picture for more input"))),
				Err(rejected) => {
					// The driver never took the picture, so the output is reusable. The
					// target is dropped with the rest of the failure paths.
					self.output = Some(rejected.output);
					return Err(Error::codec(anyhow::anyhow!("NVENC encode: {}", rejected.error)));
				}
			};
			let (data, mapped, output) = drain_output(submission)?;
			self.output = Some(output);
			mapped
				.unmap()
				.map_err(|e| Error::codec(anyhow::anyhow!("NVENC unmap CUDA input: {e}")))?;
			self.target = Some(target);
			data
		} else {
			// Everything else goes through a CPU NV12 input buffer.
			let mut input = match self.input.take() {
				Some(input) => input,
				None => self
					.session
					.create_input_buffer()
					.map_err(|e| Error::codec(anyhow::anyhow!("NVENC input buffer: {e}")))?,
			};

			let i420 = frame.surface.to_i420()?;

			// Interleave the I420 chroma planes into NV12's single UV plane.
			let (w, h) = (i420.width as usize, i420.height as usize);
			let mut uv = vec![0u8; w * h / 2];
			interleave_uv(i420.u(), i420.v(), &mut uv);

			// Write both planes honoring NVENC's chosen row stride: the
			// buffer pitch can exceed the width even for aligned widths, so a
			// flat write would shear the image. NV12 chroma rows are full
			// width (interleaved U+V) at the luma pitch.
			let mut lock = input
				.lock()
				.map_err(|e| Error::codec(anyhow::anyhow!("NVENC lock input: {e}")))?;
			let pitch = lock.pitch() as usize;
			lock.write_rows(0, pitch, i420.y(), w, h)
				.and_then(|()| lock.write_rows(pitch * h, pitch, &uv, w, h / 2))
				.map_err(|e| Error::codec(anyhow::anyhow!("NVENC write input: {e}")))?;
			drop(lock);

			let submission = match self.session.encode_picture(input, output, params) {
				Ok(Some(submission)) => submission,
				// Only lookahead or B-frames make the driver hold a picture, and this session
				// enables neither; the session refuses every later picture, so fail it.
				Ok(None) => return Err(Error::codec(anyhow::anyhow!("NVENC held a picture for more input"))),
				Err(rejected) => {
					// The driver never took the picture, so both buffers are reusable.
					self.input = Some(rejected.input);
					self.output = Some(rejected.output);
					return Err(Error::codec(anyhow::anyhow!("NVENC encode: {}", rejected.error)));
				}
			};
			let (data, input, output) = drain_output(submission)?;
			self.input = Some(input);
			self.output = Some(output);
			data
		};

		// The bitstream lock above is synchronous, so this is that frame's output.
		if !data.is_empty() {
			// Read from the bytes rather than the driver's picture type: the
			// bitstream is what a subscriber starts decoding at.
			let keyframe = keyframe_unit(self.codec, &data);
			self.ready
				.push_back(Encoded::new(frame.timestamp, Bytes::from(data), keyframe));
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// Each encode locks its own output synchronously, so nothing is buffered.
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// Retunes the running session in place: no IDR, no reset. The quality set
		// at open still applies; only the peak moves.
		self.session
			.reconfigure(bitrate.min(u32::MAX as u64) as u32)
			.map_err(|e| Error::codec(anyhow::anyhow!("NVENC set bitrate to {bitrate}: {e}")))
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn scales(&self, surface: &Surface) -> bool {
		matches!(surface, Surface::Cuda(frame) if frame.size() != self.size) && self.scaler.available(&self.cuda)
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		self.applied.clone()
	}
}

/// Block on the output bitstream and copy it out, handing back both buffers
/// for the next frame. The lock returning is also what guarantees NVENC
/// finished reading the frame's input resource, so call this while that input
/// is still alive.
fn drain_output<I>(submission: kodecs_nvenc::Submission<I>) -> Result<(Vec<u8>, I, Bitstream), Error> {
	let (data, _picture_type, input, output) = submission
		.finish()
		.map_err(|e| Error::codec(anyhow::anyhow!("NVENC lock output: {e}")))?;
	Ok((data, input, output))
}

/// The CUDA device NVENC opens: the declared Vulkan device's, the named render
/// node's, or the first, refusing a render node that is not the Vulkan device.
fn input_context(input: Option<vulkan::Device>, named: &crate::Device) -> Result<Arc<CudaContext>, Error> {
	let ordinal = cuda::ordinal(named)?;
	let Some(device) = input else {
		return CudaContext::new(ordinal.unwrap_or(0)).map_err(|e| Error::codec(anyhow::anyhow!("CUDA init: {e:?}")));
	};
	let input = vulkan_ordinal(device)?;
	if ordinal.is_some_and(|ordinal| ordinal != input) {
		return Err(Error::Unsupported(format!("{named} is not external Vulkan {device}")));
	}
	CudaContext::new(input).map_err(|e| Error::codec(anyhow::anyhow!("CUDA input device {input}: {e:?}")))
}

/// The CUDA ordinal of the declared Vulkan device, matched by UUID.
fn vulkan_ordinal(device: vulkan::Device) -> Result<usize, Error> {
	matching_driver(device)?;
	let count = CudaContext::device_count().map_err(|e| Error::codec(anyhow::anyhow!("CUDA enumerate: {e:?}")))?;
	for ordinal in 0..count {
		let physical = cudarc::driver::result::device::get(ordinal)
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA device {ordinal}: {e:?}")))?;
		let uuid = cudarc::driver::result::device::get_uuid(physical)
			.map_err(|e| Error::codec(anyhow::anyhow!("CUDA UUID: {e:?}")))?;
		if uuid.bytes.map(|byte| u8::from_ne_bytes(byte.to_ne_bytes())) == device.device_uuid {
			return Ok(ordinal as usize);
		}
	}
	Err(Error::Unsupported(format!(
		"no CUDA device matches external Vulkan {device}"
	)))
}

/// Opaque memory belongs to the exporting Vulkan driver as well as its device.
fn matching_driver(device: vulkan::Device) -> Result<(), Error> {
	use ash::vk;
	// SAFETY: load the system Vulkan implementation and retain it through the query.
	let entry = unsafe { ash::Entry::load() }
		.map_err(|e| Error::Unsupported(format!("Vulkan unavailable for {device}: {e}")))?;
	let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
	// SAFETY: the create info has no borrowed pointers beyond this call.
	let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
		.map_err(|e| Error::Unsupported(format!("Vulkan instance for {device}: {e}")))?;
	let result = (|| {
		// SAFETY: the instance and queried physical devices stay alive throughout.
		for physical in unsafe { instance.enumerate_physical_devices() }
			.map_err(|e| Error::Unsupported(format!("Vulkan devices: {e}")))?
		{
			let mut id = vk::PhysicalDeviceIDProperties::default();
			let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
			unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
			if id.device_uuid == device.device_uuid && id.driver_uuid == device.driver_uuid {
				return Ok(());
			}
		}
		Err(Error::Unsupported(format!(
			"no Vulkan driver matches external {device}"
		)))
	})();
	// SAFETY: no children or outstanding device work were created by this query.
	unsafe { instance.destroy_instance(None) };
	result
}

/// Whether cudarc's CUDA driver library can be opened without panicking.
fn cuda_driver_present() -> bool {
	// libcuda is the CUDA driver API; matches cudarc's "cuda" search.
	const CUDA: &[&str] = &["libcuda.so.1", "libcuda.so"];

	// SAFETY: we only open the library to test presence and immediately drop the
	// handle; we never call into it. Loading runs the library's initializers,
	// which is sound for this driver library.
	CUDA.iter()
		.any(|name| unsafe { libloading::Library::new(*name) }.is_ok())
}

#[cfg(test)]
fn driver_available() -> bool {
	cuda_driver_present() && Encoder::load().is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::encode::Config;

	/// On a host without the NVIDIA driver, opening NVENC must return an `Err`
	/// (so `Backend::Auto` falls back) rather than panicking in cudarc / the NVENC
	/// SDK loader. On a box that does have the driver this is a no-op.
	#[test]
	fn missing_driver_errors_instead_of_panicking() {
		if driver_available() {
			return; // real driver present: open() would legitimately try to run
		}
		let config = Config::new(1920, 1080, crate::FrameRate::new(30, 1).unwrap());
		let error = Nvenc::open(&config).err().expect("missing driver must be refused");
		assert!(
			error.to_string().contains("NVENC unavailable"),
			"unexpected error: {error}"
		);
	}

	#[test]
	fn named_nvenc_reports_the_loader_reason() {
		if driver_available() {
			return;
		}
		let mut config = Config::new(1920, 1080, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		let error = crate::encode::backend::open(&config)
			.err()
			.expect("an unavailable named backend must be refused");
		let message = error.to_string();
		assert!(message.contains(NAME), "backend missing from error: {message}");
		assert!(
			message.contains("NVENC unavailable"),
			"loader reason missing: {message}"
		);
	}
}

#[cfg(test)]
mod nvidia;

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
//! driver's minimum is refused at open (145 on an RTX 3070 Ti), so the bottom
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
use super::{Backend, Encoded, keyframe_annexb};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::frame::{Surface, cuda, interleave_uv, vulkan};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "nvenc";

/// The NVENC codec GUID for a requested [`Codec`]. The presets, GOP, and rate
/// control are codec-agnostic, so this is the only codec-dependent input.
fn codec_guid(codec: Codec) -> GUID {
	match codec {
		Codec::H264 => NV_ENC_CODEC_H264_GUID,
		Codec::H265 => NV_ENC_CODEC_HEVC_GUID,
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
	/// Whether CUDA frames are scaled into the target here: only for a resizing
	/// encoder on a driver that loads the resize kernels, so one that refuses
	/// them keeps `Frame::resize`'s CPU fallback.
	scales: bool,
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
		Encoder::load().map_err(|error| Error::codec(anyhow::anyhow!("NVENC unavailable: {error}")))?;

		// cudarc still panics while loading a missing CUDA driver. Probe it before
		// creating the context so automatic codec selection can fall through.
		if !cuda_driver_present() {
			return Err(Error::codec(anyhow::anyhow!(
				"CUDA driver library not found (libcuda); NVENC unavailable"
			)));
		}

		// cudarc 0.19's DriverError is Debug-only (no Display), so format with `{e:?}`.
		let codec_guid = codec_guid(config.codec);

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
			scales: config.resize.is_some() && cuda::scales(&cuda),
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
				Ok(submission) => submission,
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
			// SAFETY: offsets stay within the pitch*height*3/2 NV12 buffer and
			// each source plane is exactly row_bytes * rows.
			unsafe {
				lock.write_rows(0, pitch, i420.y(), w, h);
				lock.write_rows(pitch * h, pitch, &uv, w, h / 2);
			}
			drop(lock);

			let submission = match self.session.encode_picture(input, output, params) {
				Ok(submission) => submission,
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
			let keyframe = keyframe_annexb(self.codec, &data);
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
		self.scales && matches!(surface, Surface::Cuda(_))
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

	/// A mid-gray RGBA frame, encodable without a camera.
	fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
		vec![0x80u8; width as usize * height as usize * 4]
	}

	/// Wrap a 320x240 gray RGBA buffer as the `index`th frame of a 30fps stream.
	fn gray_frame(rgba: &[u8], index: u64) -> crate::Frame {
		let surface = crate::Surface::rgba(rgba, crate::Size::new(320, 240)).unwrap();
		crate::Frame::new(moq_net::Timestamp::from_micros(index * 33_333).unwrap(), surface)
	}

	/// H.264 NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
	/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
	fn h264_nal_types(annexb: &[u8]) -> Vec<u8> {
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

	/// HEVC NAL unit types in an Annex-B buffer (type = `(byte >> 1) & 0x3f`).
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

	/// Real-hardware H.264 encode through NVENC. Skipped (returns) on a box with
	/// no NVIDIA driver, so it is a no-op on GPU-less CI and validates on a real
	/// Linux + NVIDIA box. Asserts a self-contained IDR (inline SPS+PPS+slice)
	/// and, critically, that a mid-stream *forced* keyframe repeats the parameter
	/// sets: the avc3 importer relies on every IDR carrying its own SPS/PPS, which
	/// NVENC only does with `repeatSPSPPS` enabled.
	#[test]
	fn nvenc_h264_keyframes_carry_param_sets() {
		if !driver_available() {
			return;
		}
		let config = crate::encode::Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			// Driver present but NVENC still unusable (e.g. GPU busy); don't fail.
			return;
		};
		assert_eq!(encoder.name(), NAME);

		let frame = gray_rgba(320, 240);
		// Force a keyframe on frame 0 and again mid-stream at frame 5.
		let mut first = Vec::new();
		let mut forced = Vec::new();
		for i in 0..10u32 {
			if i == 0 || i == 5 {
				encoder.cut().unwrap();
			}
			let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
			let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
			if i == 0 {
				first = joined;
			} else if i == 5 {
				forced = joined;
			}
		}

		let types = h264_nal_types(&first);
		assert!(types.contains(&7), "no SPS in first IDR: {types:?}");
		assert!(types.contains(&8), "no PPS in first IDR: {types:?}");
		assert!(types.contains(&5), "first packet is not an IDR: {types:?}");

		let types = h264_nal_types(&forced);
		assert!(types.contains(&5), "forced keyframe is not an IDR: {types:?}");
		assert!(types.contains(&7), "forced IDR is missing inline SPS: {types:?}");
		assert!(types.contains(&8), "forced IDR is missing inline PPS: {types:?}");
	}

	/// Real-hardware: the H.264 SPS declares that no picture is reordered, so a
	/// decoder outputs each one as it decodes it. Same skip rule as the other
	/// hardware tests.
	#[test]
	fn nvenc_h264_sps_declares_no_reordering() {
		if !driver_available() {
			return;
		}
		let config = crate::encode::Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			return;
		};

		encoder.cut().unwrap();
		let encoded = encoder.encode_all(&gray_frame(&gray_rgba(320, 240), 0)).unwrap();
		let keyframe: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
		assert_eq!(super::super::test_util::declared_reorder(&keyframe), Some(0));
	}

	/// Every preset opens a session for both codecs on real hardware, and none
	/// holds a frame: each packet comes back from the call that submitted it,
	/// which is what lets the presets differ in effort alone. Same skip rule as
	/// the other hardware tests.
	#[test]
	fn nvenc_every_preset_opens_and_holds_nothing() {
		if !driver_available() {
			return;
		}
		for codec in [Codec::H264, Codec::H265] {
			for (preset, guid) in [
				(Preset::LowLatency, "p1"),
				(Preset::Balanced, "p4"),
				(Preset::Quality, "p7"),
			] {
				let config = crate::encode::Config {
					backend: crate::encode::Backend::Named(NAME.into()),
					codec,
					preset,
					..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
				};
				let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
					return;
				};
				assert_eq!(encoder.applied().preset, Some(preset));
				assert!(encoder.applied().controls.starts_with(guid), "{:?}", encoder.applied());

				let frame = gray_rgba(320, 240);
				for i in 0..5 {
					let encoded = encoder.encode_all(&gray_frame(&frame, i)).unwrap();
					assert_eq!(encoded.len(), 1, "{codec:?} {preset:?} held frame {i}");
				}
			}
		}
	}

	/// Rate control never drops a frame, even under a cap far below what fresh
	/// noise costs. Skips without an NVIDIA GPU.
	#[test]
	fn nvenc_codes_every_frame_under_a_tight_cap() {
		use super::super::test_util::noise_units;

		for codec in [Codec::H264, Codec::H265] {
			let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
			config.backend = crate::encode::Backend::Named(NAME.into());
			config.codec = codec;
			config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(50_000));
			config.frame_drops = FrameDrops::Never;
			let Some((fed, units)) = noise_units(&config, 30) else {
				return;
			};
			assert_eq!(units, fed, "{codec:?} dropped a frame");
		}
	}

	/// A calm scene spends well under a generous cap, held there by the target
	/// quality; a busy one is held to its cap, and to a lower one once
	/// `set_bitrate` moves the peak. One opening keyframe, so the seconds measured
	/// are rate control's alone.
	#[test]
	fn nvenc_quality_under_a_cap() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
			config.backend = crate::encode::Backend::Named(NAME.into());
			config.codec = codec;
			config.join = std::time::Duration::from_secs(10);
			let at = |bps: u64| crate::encode::Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
				..config.clone()
			};

			let Some(calm) = spend(&at(4_000_000), Scene::Calm, None) else {
				return;
			};
			assert!(
				calm.mean < 1_000_000,
				"{codec:?}: a calm scene filled the cap: {calm:?}"
			);

			let busy = spend(&at(500_000), Scene::Busy, None).unwrap();
			// H.265 settles a little under the cap on noise (85% on an RTX 3070 Ti).
			assert!(
				busy.mean > 400_000,
				"{codec:?}: a busy scene fell short of the cap: {busy:?}"
			);
			assert!(busy.peak <= 525_000, "{codec:?}: a busy scene broke the cap: {busy:?}");

			let moved = spend(&at(500_000), Scene::Busy, Some(250_000)).unwrap();
			assert!(
				(200_000..=262_500).contains(&moved.peak),
				"{codec:?}: the peak did not follow set_bitrate: {moved:?}"
			);
		}
	}

	/// A still, detailed picture's periodic keyframe is held to the VBV, a few
	/// frames of the cap; a ceiling keeps it sharp by spending past the cap
	/// instead. Skips without NVENC.
	#[test]
	fn nvenc_qp_ceiling_keeps_a_still_keyframe_sharp() {
		use super::super::test_util::still_keyframe;

		for codec in [Codec::H264, Codec::H265] {
			let at = |qp| crate::encode::Config {
				backend: crate::encode::Backend::Named(NAME.into()),
				codec,
				qp,
				..crate::encode::Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())
			};
			let Some((held, _)) = still_keyframe(&at(Qp::default())) else {
				eprintln!("skipping: no NVENC {codec:?} encoder");
				return;
			};
			let (sharp, controls) = still_keyframe(&at(Qp::default().with_max(34))).unwrap();
			assert!(controls.contains("within QP 0-34"), "{codec:?}: {controls}");
			eprintln!("{codec:?} second keyframe: {held} bytes without a ceiling, {sharp} with QP 34");
			assert!(
				sharp > 2 * held,
				"{codec:?}: the ceiling did not sharpen the keyframe: {held} -> {sharp}"
			);
		}
	}

	/// A floor above the target quality holds a calm scene coarser, and so
	/// cheaper, under a ceiling as well. Skips without NVENC.
	#[test]
	fn nvenc_qp_floor_holds_under_a_ceiling() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let at = |qp| crate::encode::Config {
				backend: crate::encode::Backend::Named(NAME.into()),
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(4_000_000)),
				codec,
				join: std::time::Duration::from_secs(10),
				qp,
				..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
			};
			let Some(floored) = spend(&at(Qp::default().with_min(38).with_max(42)), Scene::Calm, None) else {
				eprintln!("skipping: no NVENC {codec:?} encoder");
				return;
			};
			let unfloored = spend(&at(Qp::default().with_max(42)), Scene::Calm, None).unwrap();
			assert!(
				unfloored.mean > floored.mean * 3 / 2,
				"{codec:?}: a floor of 38 {floored:?} against none {unfloored:?}"
			);
		}
	}

	/// A refused retune leaves the session encoding at its last accepted rate,
	/// and a later retune is accepted by the real driver. Same skip rule as the
	/// H.264 test.
	#[test]
	fn nvenc_refused_retune_keeps_encoding() {
		if !driver_available() {
			return;
		}
		let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(1_000_000));
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			return;
		};

		let frame = gray_rgba(320, 240);
		assert!(!encoder.encode_all(&gray_frame(&frame, 0)).unwrap().is_empty());
		encoder
			.set_bitrate(moq_net::bandwidth::Rate::ZERO)
			.expect_err("a zero rate must be refused");
		assert_eq!(encoder.bitrate(), moq_net::bandwidth::Rate::from_bps(1_000_000));
		encoder
			.set_bitrate(moq_net::bandwidth::Rate::from_bps(500_000))
			.unwrap();
		for i in 1..5 {
			assert!(!encoder.encode_all(&gray_frame(&frame, i)).unwrap().is_empty());
		}
	}

	/// Real-hardware H.265 encode through NVENC. Same skip rule as the H.264 test.
	/// Asserts the HEVC GUID path emits Annex-B with a self-contained IRAP
	/// (VPS+SPS+PPS+IDR slice) and repeats them on a mid-stream forced keyframe,
	/// which the hev1 importer relies on.
	#[test]
	fn nvenc_h265_keyframes_carry_param_sets() {
		if !driver_available() {
			return;
		}
		let config = crate::encode::Config {
			codec: crate::encode::Codec::H265,
			backend: crate::encode::Backend::Named(NAME.into()),
			..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			return;
		};
		assert_eq!(encoder.name(), NAME);
		assert_eq!(encoder.codec(), crate::encode::Codec::H265);

		let frame = gray_rgba(320, 240);
		let mut first = Vec::new();
		let mut forced = Vec::new();
		for i in 0..10u32 {
			if i == 0 || i == 5 {
				encoder.cut().unwrap();
			}
			let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
			let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
			if i == 0 {
				first = joined;
			} else if i == 5 {
				forced = joined;
			}
		}

		let is_irap = |t: &u8| (16..=23).contains(t);
		let types = hevc_nal_types(&first);
		assert!(types.contains(&32), "no VPS in first IRAP: {types:?}");
		assert!(types.contains(&33), "no SPS in first IRAP: {types:?}");
		assert!(types.contains(&34), "no PPS in first IRAP: {types:?}");
		assert!(types.iter().any(is_irap), "first packet is not an IRAP: {types:?}");

		let types = hevc_nal_types(&forced);
		assert!(types.iter().any(is_irap), "forced keyframe is not an IRAP: {types:?}");
		assert!(types.contains(&32), "forced IRAP is missing inline VPS: {types:?}");
		assert!(types.contains(&33), "forced IRAP is missing inline SPS: {types:?}");
		assert!(types.contains(&34), "forced IRAP is missing inline PPS: {types:?}");
	}

	/// The capture producer never cuts and relies on the backend to insert
	/// periodic IDRs at the GOP boundary. Verify those happen without a cut and
	/// each carries inline SPS/PPS, so a mid-stream subscriber can join at any
	/// GOP boundary.
	#[test]
	fn nvenc_h264_periodic_idr_at_gop() {
		if !driver_available() {
			return;
		}
		let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.join = std::time::Duration::from_millis(100);
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			return;
		};

		let frame = gray_rgba(320, 240);
		let mut idr_frames = Vec::new();
		// Never force a keyframe (only frame 0 would be); the backend must insert
		// IDRs at frames 3 and 6 on its own.
		for i in 0..7u32 {
			let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
			let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
			let types = h264_nal_types(&joined);
			if types.contains(&5) {
				assert!(types.contains(&7), "periodic IDR at frame {i} missing SPS: {types:?}");
				assert!(types.contains(&8), "periodic IDR at frame {i} missing PPS: {types:?}");
				idr_frames.push(i);
			}
		}
		assert_eq!(idr_frames, vec![0, 3, 6], "IDRs not at the expected GOP boundaries");
	}

	/// A static RGBA gradient that varies in both axes, so the chroma planes have
	/// spatial structure and an input-pitch bug shears the decoded image.
	fn gradient_rgba(width: u32, height: u32) -> Vec<u8> {
		let (w, h) = (width as usize, height as usize);
		let mut buf = vec![0u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				let i = (y * w + x) * 4;
				buf[i] = (x * 255 / w) as u8;
				buf[i + 1] = (y * 255 / h) as u8;
				buf[i + 2] = ((x + y) * 255 / (w + h)) as u8;
				buf[i + 3] = 255;
			}
		}
		buf
	}

	/// End-to-end pitch check with no external decoder: encode a spatial gradient
	/// through NVENC, decode it with the in-crate openh264 software decoder, and
	/// assert the result matches the input. NVENC's input buffer pitch exceeds the
	/// width (e.g. 512 for 320), so a flat copy would shear the image; this guards
	/// the pitched write in [`Nvenc::encode`]. Uses a width that is not a multiple
	/// of 64 so pitch != width is actually exercised.
	#[test]
	fn nvenc_h264_pitched_write_roundtrips() {
		if !driver_available() {
			return;
		}
		let (w, h) = (300u32, 240u32);
		let config = crate::encode::Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			..crate::encode::Config::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		};
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			return;
		};

		let rgba = gradient_rgba(w, h);
		let expected = crate::frame::I420::from_rgba_inferred(&rgba, crate::Size::new(w, h)).unwrap();

		let decode_config = crate::decode::Config {
			backend: crate::decode::Backend::Software,
			..crate::decode::Config::new()
		};
		let mut decoder =
			crate::decode::backend::open(&crate::decode::backend::Codec::H264.into(), &decode_config).unwrap();

		// A static image, so every decoded frame equals the input regardless of
		// decoder latency or frame reordering.
		let mut decoded = None;
		for i in 0..10u64 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			let surface = crate::Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
			let frame = crate::Frame::new(moq_net::Timestamp::from_micros(i * 33_333).unwrap(), surface);
			for encoded in encoder.encode_all(&frame).unwrap() {
				for out in decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
					decoded = Some(out.surface.to_i420().unwrap().into_owned());
				}
			}
		}
		let decoded = decoded.expect("decoder produced at least one frame");

		// Mean absolute error per plane. A pitch bug shears the chroma and pushes
		// this well above 20; compression alone keeps it near zero.
		let mae =
			|a: &[u8], b: &[u8]| a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64;
		assert!(mae(decoded.y(), expected.y()) < 8, "Y plane corrupt (pitch?)");
		assert!(mae(decoded.u(), expected.u()) < 8, "U plane corrupt (pitch?)");
		assert!(mae(decoded.v(), expected.v()) < 8, "V plane corrupt (pitch?)");
	}

	/// A detailed pattern translated by `shift` pixels, so P-frames are cheap
	/// (pure motion) while an I-frame has to code every texel from scratch: the
	/// IDR-versus-P size ratio this produces is the one a real camera sees.
	fn textured_rgba(width: u32, height: u32, shift: usize) -> Vec<u8> {
		let (w, h) = (width as usize, height as usize);
		let mut buf = vec![0u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				let (sx, i) = (x + shift, (y * w + x) * 4);
				buf[i] = ((sx * 7) ^ (y * 13)) as u8;
				buf[i + 1] = ((sx / 3) ^ (y * 5)) as u8;
				buf[i + 2] = ((sx * 3 + y * 11) % 251) as u8;
				buf[i + 3] = 255;
			}
		}
		buf
	}

	/// Encode `frames` of scrolling texture at 720p30 / 4 Mbit/s with a 30-frame
	/// GOP and return the periodic IDR sizes, so a rate-control change can be
	/// judged by the burst it puts on the wire.
	fn idr_burst(frames: u64) -> Option<Vec<usize>> {
		if !driver_available() {
			return None;
		}
		let (w, h) = (1280u32, 720u32);
		let mut config = crate::encode::Config::new(w, h, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(4_000_000));
		config.join = std::time::Duration::from_secs(1);
		let mut encoder = crate::encode::Encoder::new(&config).ok()?;

		let mut idrs = Vec::new();
		for i in 0..frames {
			let rgba = textured_rgba(w, h, (i * 4) as usize);
			let surface = crate::Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
			let frame = crate::Frame::new(moq_net::Timestamp::from_micros(i * 33_333).unwrap(), surface);
			for encoded in encoder.encode_all(&frame).unwrap() {
				// Skip the first GOP: rate control is still converging there.
				if i < 30 {
					continue;
				}
				if h264_nal_types(&encoded.payload).contains(&5) {
					idrs.push(encoded.payload.len());
				}
			}
		}
		Some(idrs)
	}

	/// The short VBV keeps a periodic IDR to a few frames of bitrate. The
	/// preset's second-long VBV produced 300+ KB keyframes on this stream; the
	/// 3-frame one holds them near 46 KB, about 2.75 frames of the configured
	/// 4 Mbit/s / 30 fps, which is what a subscriber's jitter buffer has to
	/// absorb. Only that absolute bound is checked: in constant quality mode a
	/// P-frame of this pure motion shrinks well below the frame budget while
	/// the IDR does not (about 7.5x the mean P-frame on an RTX 3070 Ti), so a
	/// ratio to it would measure the target quality, not the burst.
	#[test]
	fn nvenc_h264_idr_burst_is_bounded() {
		let Some(idrs) = idr_burst(120) else { return };
		assert_eq!(idrs.len(), 3, "expected one IDR per 30-frame GOP after the first");
		let frame_budget = 4_000_000 / 8 / 30;
		for idr in &idrs {
			assert!(*idr < 5 * frame_budget, "IDR {idr} bytes exceeds 5 frames of bitrate");
		}
	}
}

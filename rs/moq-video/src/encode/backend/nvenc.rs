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
//! `kodecs-nvenc` starts every GOP with an IDR carrying its own parameter sets,
//! which a mid-stream subscriber's avc3 / hev1 importer needs to start decoding
//! at any keyframe, and declares in the H.264 SPS that pictures leave in decode
//! order. It owns the P/IDR structure, so [`Nvenc::encode`] forces an
//! out-of-cadence IDR to cut.
//!
//! The session's input format is NV12 (NVENC's native layout). Every frame is
//! written into the session's own [`cuda::Target`]: a CPU I420 frame is
//! interleaved and uploaded, and a CUDA frame ([`Surface::Cuda`], NVDEC output,
//! already NV12) is copied, or scaled on the GPU when resizing, so the NVDEC ->
//! NVENC transcode path never touches the CPU. The target is created and
//! registered once per session: those calls take the driver's per-GPU lock, which
//! every session in every process on the device contends for, so per frame they
//! cap the whole GPU.
//!
//! The hardware sets a floor on the picture: a session narrower than the
//! driver's minimum is refused at open (146x50 in H.264 and 130x34 in H.265 on an
//! RTX 3070 Ti, rounded up to NV12's even sides), so the bottom rung of a
//! rendition ladder can be too small for NVENC even though the GPU conversion and
//! resize handle it.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use bytes::Bytes;
use cudarc::driver::CudaContext;
use kodecs_nvenc::ErrorKind;
use kodecs_nvenc::encode::{self, Force, Framerate, Rate};

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Preset, Qp};
use super::{Backend, Encoded};
use crate::color::{Color, Matrix, Primaries, Range, Transfer};
use crate::frame::{Surface, cuda, vulkan};
use crate::gpu::record as gpu;
use crate::{Error, Frame};

pub(crate) const NAME: &str = "nvenc";

/// The NVENC codec for a requested [`Codec`]. The presets, GOP, and rate control
/// are codec-agnostic.
fn nvenc_codec(codec: Codec) -> Result<encode::Codec, Error> {
	match codec {
		Codec::H264 => Ok(encode::Codec::H264(encode::Profile::High)),
		Codec::H265 => Ok(encode::Codec::H265),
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
fn nvenc_preset(preset: Preset) -> (encode::Preset, &'static str) {
	match preset {
		Preset::LowLatency => (encode::Preset::P1, "p1"),
		Preset::Balanced => (encode::Preset::P4, "p4"),
		Preset::Quality => (encode::Preset::P7, "p7"),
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

/// The color space to state in the SPS, so a decoder doesn't fall back to
/// guessing it from the frame height. The SDR curve goes out as BT.709 (1)
/// whatever the matrix, as every backend emits it; see `Color::code_points`.
fn nvenc_color(color: Color) -> encode::Color {
	encode::Color {
		matrix: match color.matrix {
			Matrix::Bt601 => encode::Matrix::Bt601,
			Matrix::Bt709 => encode::Matrix::Bt709,
			Matrix::Bt2020 => encode::Matrix::Bt2020,
		},
		primaries: match color.primaries {
			Primaries::Smpte170m => encode::Primaries::Smpte170m,
			Primaries::Bt470bg => encode::Primaries::Bt470bg,
			Primaries::Bt709 => encode::Primaries::Bt709,
			Primaries::Bt2020 => encode::Primaries::Bt2020,
		},
		transfer: match color.transfer {
			Transfer::Bt709 => encode::Transfer::Bt709,
			Transfer::Pq => encode::Transfer::Pq,
			Transfer::Hlg => encode::Transfer::Hlg,
		},
		full_range: color.range == Range::Full,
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

/// Live conversions one encoder may hold before refusing another frame.
const CONVERSIONS: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// External Vulkan input, declared by [`Config::input`].
struct External {
	/// The space the bitstream declares, so the one images are converted to.
	color: Color,
	/// Loaded at open, so a driver that cannot convert is refused while another
	/// backend can still be chosen.
	kernel: cuda::ConvertKernel,
	/// Opened by the first image this encoder converts itself, since it holds a
	/// worker thread and a pool: a probe sees no image, and a rendition
	/// usually reuses the conversion another one cached on the image. Not shared
	/// between encoders, whose captures would compete for its pool.
	converter: Option<cuda::Converter>,
}

impl External {
	/// The converter, opened the first time.
	fn converter(&mut self) -> Result<&cuda::Converter, Error> {
		let converter = match self.converter.take() {
			Some(converter) => converter,
			None => cuda::Converter::new(&self.kernel, self.color, CONVERSIONS)?,
		};
		Ok(self.converter.insert(converter))
	}
}

pub(crate) struct Nvenc {
	encoder: encode::Encoder,
	/// What every frame is written into for encoding, created by the first one.
	target: Option<cuda::Target>,
	applied: Applied,
	cuda: Arc<CudaContext>,
	size: crate::Size,
	/// Absent when no device was declared, which refuses external images.
	external: Option<External>,
	/// Only CUDA input needs a resize capability check. Probes feed exact-size CPU frames.
	scaler: cuda::Scaler,
	ready: VecDeque<Encoded>,
	gpu: gpu::Session,
}

impl Nvenc {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let codec = nvenc_codec(config.codec)?;
		let cuda = input_context(config.input, &config.device)?;
		let gpu = gpu::Context::open(gpu::Identity::Uuid(cuda::uuid(cuda.cu_device())?));

		// Constant quality under a peak: the target quality alone decides what a
		// frame spends until the peak, the cap, binds. Every NVENC generation has
		// VBR, so there is no CBR fallback to choose.
		let cap = config.resolved_bitrate().as_bps().min(u32::MAX as u64) as u32;
		// A VBV of a few frames, not a second of bitrate: CBR spent that second on
		// every IDR, a 720p keyframe at 20+ frames' worth of bits (see
		// `nvenc_h264_idr_burst_is_bounded`), which the wire, the decoder, and a
		// one-frame jitter buffer all pay for once per GOP as a visible hitch.
		// `set_bitrate` keeps the buffer the same number of frames as the peak
		// moves.
		let vbv = (u64::from(cap) * u64::from(VBV_FRAMES) / u64::from(config.framerate.rounded().max(1)))
			.min(u64::from(u32::MAX)) as u32;
		let (preset, label) = nvenc_preset(config.preset);
		let quality = target_quality(config.codec);

		let mut options = encode::Config::new(
			codec,
			kodecs_nvenc::cuda::Size::new(config.width, config.height),
			Framerate::new(config.framerate.numerator(), config.framerate.denominator()),
			Rate::Quality {
				level: quality,
				bitrate: cap,
				buffer: vbv,
			},
			nvenc_color(config.resolved_color()),
		);
		options.preset = preset;
		// The session keeps these bounds as `set_bitrate` moves the peak.
		options.qp = encode::Qp {
			min: config.qp.min,
			max: config.qp.max,
		};
		options.gop = NonZeroU32::new(config.keyframe_interval());

		let encoder = encode::Encoder::open(&cuda, &options).map_err(failed(&gpu, "open"))?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			width = config.width,
			height = config.height,
			"opened encoder"
		);
		let bounds = qp_bounds(config.qp);
		Ok(Box::new(Self {
			encoder,
			gpu: gpu.session(gpu::Role::Encoder),
			// Every control above is checked, so a session that started has them all.
			// NVENC's rate control has no frame skip: under VBV pressure it raises the
			// quantizer, and every picture still yields a bitstream.
			applied: Applied::new(
				config.preset,
				format!(
					"{label}, low-latency tuning, no B-frames, CQ {quality}{bounds} under the cap, {VBV_FRAMES}-frame VBV, no frame skipping"
				),
			)
			.with_frame_drops(FrameDrops::Never),
			external: config
				.input
				.map(|_| {
					Ok::<_, Error>(External {
						color: config.resolved_color(),
						kernel: cuda::ConvertKernel::load(&cuda)?,
						converter: None,
					})
				})
				.transpose()?,
			scaler: cuda::Scaler::default(),
			target: None,
			size: config.size(),
			ready: VecDeque::new(),
			cuda,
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
				let external = self.external.as_mut().ok_or_else(|| {
					Error::Unsupported(format!(
						"NVENC was not opened for external Vulkan {}",
						image.image().device
					))
				})?;
				converted = image.converted(external.color, || {
					let converter = external.converter()?;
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

		// Held locally and put back only after a clean encode: NVENC may still
		// read a target whose encode failed, so any failure drops it instead and
		// it is never written again. The next frame gets a new target.
		let mut target = match self.target.take() {
			Some(target) => target,
			None => cuda::Target::new(&self.cuda, self.size)?,
		};
		match gpu {
			Some(gpu) => target.fill(gpu)?,
			None => target.upload(&*frame.surface.to_i420()?)?,
		}
		let force = if cut { Force::Idr } else { Force::None };
		let encoded = self
			.encoder
			.encode(target.buffer(), force)
			.map_err(failed(&self.gpu, "encode"))?;
		self.gpu.worked();
		self.target = Some(target);

		if !encoded.data.is_empty() {
			self.ready.push_back(Encoded::new(
				frame.timestamp,
				Bytes::from(encoded.data),
				encoded.keyframe,
			));
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// Each encode returns its own output, so nothing is buffered.
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// Retunes the running session in place: no IDR, no reset. The quality set
		// at open still applies; only the peak moves.
		self.encoder
			.set_bitrate(bitrate.min(u32::MAX as u64) as u32)
			.map_err(failed(&self.gpu, format_args!("set bitrate to {bitrate}")))
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn rehearsal(&self) -> Option<u32> {
		// The rehearsed keyframe drains the VBV, which refills a frame at a time.
		// Coded again at once, the opening one got under half a running one's bytes.
		Some(VBV_FRAMES)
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

/// Name a failed `operation`, and record the device as lost if that is why.
fn failed(gpu: &gpu::Context, operation: impl std::fmt::Display) -> impl FnOnce(encode::Error) -> Error {
	move |error| {
		// scan:allow(error-branch, api): NVENC's device-lost error, which marks the shared GPU context lost
		if let encode::Error::Call { error, .. } | encode::Error::Ended { error, .. } = &error
			&& error.kind() == ErrorKind::DeviceNotExist
		{
			gpu.lost();
		}
		Error::codec(anyhow::anyhow!("NVENC {operation}: {error}"))
	}
}

/// The CUDA device NVENC opens: the declared Vulkan device's, the named render
/// node's, or the first, refusing a render node that is not the Vulkan device.
fn input_context(input: Option<vulkan::Device>, named: &crate::Device) -> Result<Arc<CudaContext>, Error> {
	let ordinal = cuda::ordinal(named)?;
	let Some(device) = input else {
		return open_context(ordinal.unwrap_or(0));
	};
	let input = vulkan_ordinal(device)?;
	if ordinal.is_some_and(|ordinal| ordinal != input) {
		return Err(Error::Unsupported(format!("{named} is not external Vulkan {device}")));
	}
	open_context(input)
}

fn open_context(ordinal: usize) -> Result<Arc<CudaContext>, Error> {
	kodecs_nvenc::cuda::open(ordinal)
		.map_err(|e| Error::codec(anyhow::anyhow!("NVENC unavailable: CUDA device {ordinal}: {e}")))
}

/// The CUDA ordinal of the declared Vulkan device, matched by UUID.
fn vulkan_ordinal(device: vulkan::Device) -> Result<usize, Error> {
	// Opaque memory belongs to the exporting Vulkan driver as well as its device.
	crate::gpu::vulkan::Instance::open()?
		.find(|id| id.device_uuid == device.device_uuid && id.driver_uuid == device.driver_uuid)?
		.ok_or_else(|| Error::Unsupported(format!("no Vulkan driver matches external {device}")))?;
	for ordinal in 0..cuda::device_count()? {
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::encode::Config;

	/// On a host without the NVIDIA driver, opening NVENC must return an `Err`
	/// (so `Backend::Auto` falls back) rather than panicking in cudarc / the NVENC
	/// loader. On a box that does have the driver this is a no-op.
	#[test]
	fn missing_driver_errors_instead_of_panicking() {
		if cuda::device_count().is_ok() {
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
		if cuda::device_count().is_ok() {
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

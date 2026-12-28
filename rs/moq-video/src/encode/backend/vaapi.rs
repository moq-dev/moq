//! Intel/AMD VAAPI hardware backend via the `kodecs-vaapi` crate on Linux.
//!
//! `kodecs-vaapi` is a focused VA-API H.264, H.265 and AV1 encoder forked and trimmed
//! from cros-libva + discord/cros-codecs. It emits an Annex-B elementary stream
//! with the parameter sets in band, matching avc3 and hev1, and labels the color
//! space in the VUI. H.265 is the Main profile. AV1 is the Main profile too, as
//! OBUs with a sequence header on every keyframe, matching av01.
//!
//! AV1 cannot crop a padded picture, so a size off the driver's alignment is
//! rounded down to it when [`Config::resize`] allows scaling, and refused at open
//! otherwise. A device with no AV1 encoder (before Intel Arc and Meteor Lake, or
//! AMD RDNA3) refuses at open too.
//!
//! libva is `dlopen`'d at runtime, so a VAAPI-enabled build
//! needs no libva at build time and the binary carries no `NEEDED libva`. A
//! libva-less host, or a present-but-unusable VA stack (no render node, no usable
//! driver), makes `Encoder::new` return an error; under automatic selection
//! [`backend::open`](super::open) then moves on to openh264, like the NVENC backend.
//! The render node is the one the decoder and the GPU resize share, unless that
//! one cannot encode the codec or the picture's size, and `Config::device` can name it; see
//! `frame::vaapi::device`.
//!
//! A [`Surface::DmaBuf`] is encoded without touching the CPU. An NV12 buffer at
//! the encoder's size (a VA-API decode, or one [`Surface::resize`] already
//! scaled on the GPU) is imported and encoded in place when the encoder codes
//! exactly that size, with no padding to whole coding blocks. Anything else the
//! driver imports, packed RGB
//! from a PipeWire screen capture above all, goes through the video processor
//! into the encoder's own surface first. RGB and YUV labelled with another
//! space are converted into the stream's; unlabelled YUV is taken to be in it.
//!
//! When the driver refuses a buffer, the backend says so once and sends it and
//! every later buffer of the same format and modifier through the CPU path. A
//! failure before the driver sees the buffer, such as a producer fence that
//! times out, sends that frame alone there. An encode that fails is an error, as
//! it is for a CPU frame, and says nothing about the next buffer.
//!
//! Every other surface takes the CPU path: [`Surface::to_i420`], interleaved to
//! NV12, and uploaded.
//!
//! Validated on Intel Meteor Lake with iHD 26.1.5: the tests below encode CPU
//! frames, VA-API decodes handed over as DMA-BUFs, and packed RGB buffers at
//! and above the encoder's size, decode each stream with kodecs-h264, and compare
//! pixels. The H.265 case decodes with the VA-API decoder, since there is no
//! software one, and was validated on Intel Arrow Lake (iHD 26.1.2). All of
//! them, ignored ones included, also pass on an AMD RX 9070 with radeonsi (Mesa
//! 26.2.6). They skip on a machine without a VA-API device, except the ignored
//! `vaapi_gpu` ones, which request hardware explicitly and fail without it.
//!
//! `vaapi_gpu` checks AV1 by decoding with FFmpeg. It passes on an RX 9070 (Mesa
//! 26.3.1), which codes multiples of 8 by 2, and on Intel Arrow Lake (iHD
//! 26.3.5), which codes any even size. A Radeon 610M (RDNA2) has no AV1 encoder
//! and refuses at open.

use std::collections::{HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::PathBuf;

use bytes::Bytes;
use kodecs_vaapi::encode::{Config as VaapiConfig, Encoded as Unit, Encoder, HRD_FRAMES, Limits, RateControl};

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Preset, Qp};
use super::{Backend, Encoded, Minimum};
use crate::color::Matrix;
use crate::frame::{DmaBuf, DrmFormat, I420, vaapi};
use crate::gpu::record as gpu;
use crate::{Color, Error, Frame, Size, Surface};

pub(crate) const NAME: &str = "vaapi";

pub(crate) struct Vaapi {
	encoder: Encoder,
	codec: Codec,
	size: Size,
	/// Buffer layouts the driver refused to encode, by format and modifier, so
	/// each costs one failed attempt rather than one per frame.
	refused: HashSet<(DrmFormat, u64)>,
	/// The CPU path's NV12 staging buffer, kept so a frame reuses the last one's
	/// allocation.
	nv12: Vec<u8>,
	ready: VecDeque<Encoded>,
	gpu: gpu::Session,
	/// Frames encoded from a DMA-BUF on the GPU, for the tests to tell the two
	/// paths apart.
	#[cfg(test)]
	gpu_frames: u64,
}

impl Vaapi {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(config)?))
	}

	fn new(config: &Config) -> Result<Self, Error> {
		let bitrate = rate(config.resolved_bitrate().as_bps())?;
		let interval = config.keyframe_interval();
		let color = check(config)?;
		let codec = va_codec(config.codec);
		let (min_qp, max_qp) = match config.codec {
			Codec::Av1 => qindices(config.qp),
			_ => config.qp.resolve(kodecs_vaapi::encode::DEFAULT_MIN_QP),
		};
		// With no node that takes the picture, open the usual one for its reason.
		let (device, size) = match place(config, vaapi::encoders(codec, config.device.render())) {
			Some((node, size)) => (Some(node), size),
			None => (vaapi::device(codec, config.device.render()), config.size()),
		};
		let vaapi = VaapiConfig {
			codec,
			width: size.width,
			height: size.height,
			framerate: config.framerate.rounded(),
			bitrate,
			gop: NonZeroU32::new(interval).unwrap_or(NonZeroU32::MIN),
			qp: Some(min_qp..=max_qp),
			device,
			color,
		};
		let encoder = Encoder::new(vaapi).map_err(|e| Error::codec(anyhow::anyhow!("VAAPI encoder init: {e:?}")))?;

		tracing::info!(
			encoder = NAME,
			codec = ?config.codec,
			device = ?encoder.config().device,
			width = size.width,
			height = size.height,
			"opened encoder"
		);
		let node = encoder
			.config()
			.device
			.as_deref()
			.expect("kodecs-vaapi records the node it opened");
		Ok(Self {
			gpu: vaapi::context(node)?.session(gpu::Role::Encoder),
			encoder,
			codec: config.codec,
			size,
			refused: HashSet::new(),
			nv12: Vec::new(),
			ready: VecDeque::new(),
			#[cfg(test)]
			gpu_frames: 0,
		})
	}

	/// Encodes `buffer` on the GPU, or returns `None` when it has to go through the CPU instead.
	///
	/// Holds the producer's lease until the encode has read the buffer.
	fn encode_dmabuf(&mut self, buffer: &DmaBuf, cut: bool) -> Result<Option<Unit>, Error> {
		let key = (buffer.format(), buffer.modifier());
		if self.refused.contains(&key) {
			return Ok(None);
		}
		let (descriptor, lease) = match vaapi::import(buffer) {
			Ok(imported) => imported,
			Err(err) => {
				tracing::debug!(encoder = NAME, %err, "DMA-BUF export failed; encoding this frame through the CPU");
				return Ok(None);
			}
		};
		let unit = self.encoder.encode_dmabuf(descriptor, cut);
		drop(lease);
		match unit {
			Ok(unit) => {
				#[cfg(test)]
				{
					self.gpu_frames += 1;
				}
				Ok(Some(unit))
			}
			Err(kodecs_vaapi::Error::Refused(err)) => {
				tracing::warn!(
					encoder = NAME,
					format = ?key.0,
					modifier = format_args!("{:#x}", key.1),
					err = format!("{err:#}"),
					"VAAPI cannot encode this DMA-BUF layout on the GPU; encoding it through the CPU from now on"
				);
				self.refused.insert(key);
				Ok(None)
			}
			Err(err) => Err(Error::codec(anyhow::Error::from(err).context("VAAPI encode"))),
		}
	}

	fn encode_cpu(&mut self, frame: &Frame, cut: bool) -> Result<Unit, Error> {
		let i420 = frame.surface.to_i420()?;
		i420_to_nv12(&i420, &mut self.nv12);
		self.encoder
			.encode_nv12(&self.nv12, cut)
			.map_err(|e| Error::codec(e.context("VAAPI encode")))
	}
}

impl Backend for Vaapi {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let gpu = match &frame.surface {
			Surface::DmaBuf(buffer) => self.encode_dmabuf(buffer, cut)?,
			_ => None,
		};
		let unit = match gpu {
			Some(unit) => unit,
			None => self.encode_cpu(frame, cut)?,
		};
		self.gpu.worked();

		// Submitted and read back within the call, so this is that frame's output.
		if !unit.data.is_empty() {
			self.ready
				.push_back(Encoded::new(frame.timestamp, Bytes::from(unit.data), unit.keyframe));
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// The encoder submits and reads back synchronously per frame, so nothing
		// is ever buffered.
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// The rate control parameters go out with every frame, so the new rate
		// applies from the next one without an IDR.
		self.encoder.set_bitrate(rate(bitrate)?);
		Ok(())
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn rehearsal(&self) -> Option<u32> {
		// radeonsi's H.264 and H.265. The flat pictures shrink its next AV1 keyframe
		// to a tenth, and push iHD's H.264 over the bitrate when a still scene wakes.
		let measured = self.encoder.rate_control() == RateControl::Constant && self.codec != Codec::Av1;
		// The rehearsed keyframe drains the HRD buffer. With no refill, the pictures
		// after the opening one starved, up to 17 VMAF points down.
		measured.then_some(HRD_FRAMES)
	}

	fn size(&self) -> Option<Size> {
		Some(self.size)
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		// kodecs-vaapi codes IDR and P pictures one frame at a time and exposes no
		// effort control, so every preset gets the same controls. It sets
		// `disable_frame_skip` on every picture, so rate control never drops one.
		let rate = match self.encoder.rate_control() {
			RateControl::Variable => "VBR",
			RateControl::Constant => "CBR",
		};
		let qp = self
			.encoder
			.config()
			.qp
			.as_ref()
			.expect("Vaapi::new sets an explicit QP range");
		let scale = match self.codec {
			Codec::Av1 => "qindex",
			_ => "QP",
		};
		Applied::new(
			Preset::LowLatency,
			format!(
				"IDR/P only, one frame in flight, {rate} within {scale} {}-{}, {HRD_FRAMES}-frame HRD, no frame skipping",
				qp.start(),
				qp.end()
			),
		)
		.with_frame_drops(FrameDrops::Never)
	}
}

fn va_codec(codec: Codec) -> kodecs_vaapi::Codec {
	match codec {
		Codec::H264 => kodecs_vaapi::Codec::H264,
		Codec::H265 => kodecs_vaapi::Codec::H265,
		Codec::Av1 => kodecs_vaapi::Codec::Av1,
	}
}

/// Refuses what no picture size makes VA-API take, and returns the color it signals.
fn check(config: &Config) -> Result<kodecs_vaapi::Color, Error> {
	// kodecs-vaapi derives the VUI's primaries and transfer from the matrix, the
	// way SD and HD video pair them, so any other pairing is refused.
	let color = config.resolved_color();
	let paired = match color.matrix {
		Matrix::Bt601 => Color::BT601,
		_ => Color::BT709,
	};
	if color != paired.with_range(color.range) {
		return Err(Error::Unsupported(format!("VA-API cannot signal {color:?}")));
	}
	if config.qp.max == Some(0) {
		// libva reads a zero ceiling as none at all.
		return Err(Error::UnsupportedConfig("VA-API cannot hold a QP ceiling of 0".into()));
	}
	vaapi::color(color)
}

/// The size a driver with `limits` is asked to encode for `config`.
fn encoded_size(config: &Config, limits: &Limits) -> Size {
	match config.codec == Codec::Av1 && config.resize.is_some() {
		true => align(config.size(), limits.visible_alignment()),
		false => config.size(),
	}
}

/// The first of `encoders` whose driver takes `config`'s picture, and the size it encodes.
fn place(config: &Config, mut encoders: impl Iterator<Item = (PathBuf, Limits)>) -> Option<(PathBuf, Size)> {
	encoders.find_map(|(node, limits)| {
		let size = encoded_size(config, &limits);
		limits.check(size.width, size.height).is_ok().then_some((node, size))
	})
}

/// `bps` as `kodecs-vaapi` takes it, held to the highest rate it can carry.
fn rate(bps: u64) -> Result<NonZeroU32, Error> {
	NonZeroU32::new(bps.min(u32::MAX.into()) as u32)
		.ok_or_else(|| Error::codec(anyhow::anyhow!("VAAPI needs a bitrate above 0")))
}

/// The minimum that keeps `config`'s picture from the first render node it is too
/// small for, unless another takes it or [`check`] refuses `config`, since size is then
/// not why the open failed; see [`Candidate::below`](super::Candidate::below).
pub(super) fn below(config: &Config) -> Option<Minimum> {
	check(config).ok()?;
	let encoders = || vaapi::encoders(va_codec(config.codec), config.device.render());
	match place(config, encoders()) {
		Some(_) => None,
		None => encoders().find_map(|(_, limits)| excluded(config, limits)),
	}
}

/// The driver's minimum, when it alone rules out `config`'s picture: `limits` takes
/// the picture without it. The check compares the coded size, so a picture the
/// driver pads up to its minimum is not below it.
fn excluded(config: &Config, limits: Limits) -> Option<Minimum> {
	let size = encoded_size(config, &limits);
	let mut unbounded = limits;
	(unbounded.min_width, unbounded.min_height) = (None, None);
	let takes = |limits: Limits| limits.check(size.width, size.height).is_ok();
	(!takes(limits) && takes(unbounded)).then_some(Minimum {
		width: limits.min_width,
		height: limits.min_height,
	})
}

/// The AV1 floor without a [`Qp::min`]: `kodecs-vaapi`'s own default, which it
/// measured as the coarsest that kept a 720p30 talking head at VMAF 95 on
/// radeonsi.
const DEFAULT_MIN_QINDEX: u8 = 32;

/// The AV1 quantizer index (`base_q_idx`) for each H.264 QP: the 8-bit AC
/// quantizer step (AV1 spec 7.12.2, in eighths) nearest H.264's
/// `2^((QP - 4) / 6)`, so a [`Qp`] bound means the same coarseness in every codec
/// and both scales end at the same step. Never 0, which AV1 codes losslessly.
const QINDEX: [u8; Qp::LIMIT as usize + 1] = [
	1, 1, 1, 1, 1, 2, 3, 4, 6, 7, 9, 11, 13, 16, 18, 22, 25, 29, 33, 38, 44, 50, 57, 65, 74, 84, 95, 101, 108, 116,
	123, 130, 137, 143, 150, 156, 163, 169, 176, 182, 188, 194, 201, 207, 213, 219, 225, 231, 237, 243, 249, 255,
];

/// The AV1 quantizer indices `qp` bounds, a ceiling pulling the default floor
/// down to it as [`Qp::resolve`] does.
fn qindices(qp: Qp) -> (u8, u8) {
	let index = |qp: u8| QINDEX[usize::from(qp.min(Qp::LIMIT))];
	let max = qp.max.map_or(u8::MAX, index);
	(qp.min.map_or(DEFAULT_MIN_QINDEX, index).min(max), max)
}

/// Rounds `size` down to multiples of `alignment`, or leaves it for the open to
/// refuse when that is nothing.
fn align(size: Size, alignment: (u32, u32)) -> Size {
	// 4:2:0 chroma needs even sides whatever the driver says.
	let side = |pixels: u32, to: u32| pixels - pixels % to.max(2);
	let aligned = Size::new(side(size.width, alignment.0), side(size.height, alignment.1));
	match aligned.width == 0 || aligned.height == 0 {
		true => size,
		false => aligned,
	}
}

/// Interleave tightly-packed I420 into tightly-packed NV12 in `out`: copy Y
/// as-is, then interleave U and V into the chroma plane.
///
/// `out` is resized to the frame and every byte of it is written, so it can be
/// reused from frame to frame without clearing.
fn i420_to_nv12(i420: &I420, out: &mut Vec<u8>) {
	let (w, h) = (i420.width as usize, i420.height as usize);
	let (cw, ch) = (w / 2, h / 2);

	out.resize(w * h + 2 * cw * ch, 0);
	let (y, uv) = out.split_at_mut(w * h);
	y.copy_from_slice(i420.y());
	for ((pair, &u), &v) in uv.as_chunks_mut::<2>().0.iter_mut().zip(i420.u()).zip(i420.v()) {
		*pair = [u, v];
	}
}

// `openh264` encodes the source stream the DMA-BUF tests decode.
#[cfg(all(test, feature = "openh264"))]
mod tests {
	use moq_net::Timestamp;

	use super::*;
	use crate::decode::backend as decode_backend;
	use crate::decode::{Backend as DecodeBackend, Codec as DecodeCodec, Config as DecodeConfig};
	use crate::encode::{Backend as EncodeBackend, Encoder as CrateEncoder, Qp};
	use crate::{FrameRate, Output, Size};

	const WIDTH: u32 = 320;
	const HEIGHT: u32 = 240;

	fn config() -> Config {
		config_at(Size::new(WIDTH, HEIGHT))
	}

	fn config_at(size: Size) -> Config {
		Config {
			backend: EncodeBackend::Named(NAME.into()),
			..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
		}
	}

	/// Real hardware only: the backend itself, so a test can see which path
	/// it took, or `None` to skip on a box with no VA-API H.264 encoder.
	fn backend() -> Option<Vaapi> {
		match Vaapi::new(&config()) {
			Ok(backend) => Some(backend),
			Err(err) => {
				eprintln!("skipping: no VA-API H.264 encoder: {err}");
				None
			}
		}
	}

	fn decoder(name: &str, output: Output) -> Box<dyn decode_backend::Backend> {
		let config = DecodeConfig {
			backend: DecodeBackend::Named(name.into()),
			output,
			..DecodeConfig::new()
		};
		decode_backend::open(&DecodeCodec::H264.into(), &config).expect("open the decoder")
	}

	/// A static RGBA gradient that varies in both axes, so the chroma planes have
	/// spatial structure and a pitch or plane-split bug corrupts the picture.
	fn gradient_rgba(size: Size) -> Vec<u8> {
		let (w, h) = (size.width as usize, size.height as usize);
		let mut rgba = vec![0u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				let i = (y * w + x) * 4;
				rgba[i] = (x * 255 / w) as u8;
				rgba[i + 1] = (y * 255 / h) as u8;
				rgba[i + 2] = ((x + y) * 255 / (w + h)) as u8;
				rgba[i + 3] = 255;
			}
		}
		rgba
	}

	/// Mean absolute difference between two planes.
	fn mae(a: &[u8], b: &[u8]) -> u64 {
		assert_eq!(a.len(), b.len());
		a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64
	}

	fn at(index: u64) -> Timestamp {
		Timestamp::from_micros(index * 33_333).unwrap()
	}

	/// Encodes each frame with `backend` and decodes the stream with kodecs-h264,
	/// an independent decoder.
	fn round_trip(backend: &mut Vaapi, frames: &[Frame]) -> Vec<Frame> {
		let mut software = decoder("kodecs-h264", Output::Cpu);
		let mut decoded = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			for encoded in backend.encode_all(frame, index == 0).expect("encode") {
				decoded.extend(
					software
						.decode_all(encoded.payload, encoded.timestamp, index == 0)
						.expect("decode"),
				);
			}
		}
		decoded.extend(software.flush_all().expect("flush"));
		assert_eq!(decoded.len(), frames.len(), "pictures went missing");
		decoded
	}

	/// Asserts every plane of `decoded` is within `tolerance` of `expected` on average.
	///
	/// A lossy round trip of this smooth gradient lands within 2 to 4 code
	/// values; 8 (10 across two generations of coding) leaves room for encoder
	/// variation while a swapped chroma plane or a stride bug misses by 30 or
	/// more.
	fn assert_close(decoded: &Frame, expected: &I420, tolerance: u64) {
		let i420 = decoded.surface.to_i420().unwrap();
		assert_eq!((i420.width(), i420.height()), (expected.width(), expected.height()));
		for (plane, (a, b)) in [
			(i420.y(), expected.y()),
			(i420.u(), expected.u()),
			(i420.v(), expected.v()),
		]
		.into_iter()
		.enumerate()
		{
			let error = mae(a, b);
			assert!(error < tolerance, "plane {plane} is off by {error} on average");
		}
	}

	/// The reused staging buffer takes each frame's size and carries nothing
	/// over from a larger frame before it. Needs no hardware.
	#[test]
	fn the_nv12_staging_buffer_is_rewritten_per_frame() {
		let mut nv12 = Vec::new();
		let large = Size::new(64, 64);
		let large = I420::from_rgba_inferred(&gradient_rgba(large), large).unwrap();
		i420_to_nv12(&large, &mut nv12);

		let small = Size::new(32, 16);
		let small = I420::from_rgba_inferred(&gradient_rgba(small), small).unwrap();
		i420_to_nv12(&small, &mut nv12);

		let luma = small.y().len();
		assert_eq!(nv12.len(), luma * 3 / 2);
		assert_eq!(&nv12[..luma], small.y());
		for (index, pair) in nv12[luma..].as_chunks::<2>().0.iter().enumerate() {
			assert_eq!(*pair, [small.u()[index], small.v()[index]], "chroma pair {index}");
		}
	}

	/// CPU frames come back from an independent decoder as the picture that
	/// went in, which a stride or chroma-order bug in the upload would break.
	#[test]
	fn cpu_frames_round_trip_through_a_software_decoder() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();
		let frames: Vec<Frame> = (0..5)
			.map(|i| Frame::new(at(i), Surface::rgba(&rgba, size).unwrap()))
			.collect();

		for frame in round_trip(&mut backend, &frames) {
			assert_close(&frame, &expected, 8);
		}
	}

	/// A VA-API decode handed out as DMA-BUFs is re-encoded without leaving the
	/// GPU, the transcode path, and still carries the picture.
	#[test]
	fn decoded_dmabufs_are_encoded_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();

		// A software-encoded source stream, decoded by VA-API into DMA-BUFs.
		let mut source = CrateEncoder::new(&Config {
			backend: EncodeBackend::Software,
			..Config::new(WIDTH, HEIGHT, FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let mut hardware = decoder(NAME, Output::Native);
		let mut frames = Vec::new();
		for i in 0..5 {
			if i == 0 {
				source.cut().unwrap();
			}
			let frame = Frame::new(at(i), Surface::rgba(&rgba, size).unwrap());
			for encoded in source.encode_all(&frame).unwrap() {
				frames.extend(hardware.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap());
			}
		}
		frames.extend(hardware.flush_all().unwrap());
		assert!(
			frames.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
			"the decoder handed out CPU frames, so nothing here tests the GPU path"
		);

		let decoded = round_trip(&mut backend, &frames);
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		for frame in decoded {
			// Two generations of lossy coding.
			assert_close(&frame, &expected, 10);
		}
	}

	/// A packed RGB DMA-BUF, what a PipeWire screen capture delivers, is scaled
	/// and converted on the GPU and encoded from there.
	#[test]
	fn an_rgb_dmabuf_is_scaled_and_encoded_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let source_size = Size::new(WIDTH * 2, HEIGHT * 2);
		let rgba = gradient_rgba(source_size);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, source_size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let frame = Frame::new(at(0), Surface::DmaBuf(buffer));

		let scaled = frame
			.resize(Size::new(WIDTH, HEIGHT), &crate::resize::Config::default())
			.expect("resize");
		let Surface::DmaBuf(ref buffer) = scaled.surface else {
			panic!("the resize left the GPU");
		};
		assert_eq!(buffer.format(), crate::DrmFormat::NV12);
		assert_eq!((buffer.width(), buffer.height()), (WIDTH, HEIGHT));

		let expected = I420::from_rgba_inferred(&rgba, source_size)
			.unwrap()
			.resize(Size::new(WIDTH, HEIGHT))
			.unwrap();
		// The GPU read-back of the scaled buffer, before any coding.
		let read_back = scaled.surface.to_i420().expect("read the scaled buffer back");
		assert_eq!(read_back.color(), Some(crate::Color::infer(source_size)));

		let decoded = round_trip(&mut backend, std::slice::from_ref(&scaled));
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		assert_close(&decoded[0], &expected, 10);
	}

	/// The encoder takes a packed RGB DMA-BUF at its own size directly.
	#[test]
	fn an_rgb_dmabuf_at_the_encoder_size_is_converted_on_the_gpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, size) else {
			eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
			return;
		};
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();

		let decoded = round_trip(&mut backend, &[Frame::new(at(0), Surface::DmaBuf(buffer))]);
		assert!(
			backend.gpu_frames > 0 && backend.refused.is_empty(),
			"the encoder fell back to the CPU"
		);
		assert_close(&decoded[0], &expected, 10);
	}

	/// H.265 takes the same GPU path: a packed RGB DMA-BUF is converted on the
	/// GPU and encoded from there, and the VA-API decoder, the H.265 decoder a
	/// Linux box without NVIDIA has, gets the picture back.
	#[test]
	fn an_rgb_dmabuf_is_encoded_as_h265_on_the_gpu() {
		// radeonsi encodes H.265 no narrower than 384.
		let size = Size::new(640, 480);
		let Ok(mut backend) = Vaapi::new(&Config {
			backend: EncodeBackend::Named(NAME.into()),
			codec: Codec::H265,
			..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
		}) else {
			eprintln!("skipping: no VA-API H.265 encoder");
			return;
		};
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();
		let mut frames = Vec::new();
		for i in 0..3 {
			let Some(buffer) = vaapi::testing::bgrx_dmabuf(&rgba, size) else {
				eprintln!("skipping: no VA-API device to allocate a BGRX surface on");
				return;
			};
			frames.push(Frame::new(at(i), Surface::DmaBuf(buffer)));
		}
		let config = DecodeConfig {
			backend: DecodeBackend::Named(NAME.into()),
			output: Output::Cpu,
			..DecodeConfig::new()
		};
		let mut hardware = decode_backend::open(&DecodeCodec::H265.into(), &config).expect("the VA-API H.265 decoder");

		let mut decoded = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			for encoded in backend.encode_all(frame, index == 0).expect("encode") {
				assert_eq!(encoded.keyframe, index == 0, "picture {index} keyframe flag");
				decoded.extend(
					hardware
						.decode_all(encoded.payload, encoded.timestamp, encoded.keyframe)
						.expect("decode"),
				);
			}
		}
		decoded.extend(hardware.flush_all().expect("flush"));
		assert_eq!(backend.gpu_frames, 3, "the encoder fell back to the CPU");
		assert!(backend.refused.is_empty());
		assert_eq!(decoded.len(), frames.len(), "pictures went missing");
		for frame in decoded {
			assert_close(&frame, &expected, 10);
		}
	}

	/// A bitrate change reaches the encoder instead of being refused.
	#[test]
	fn the_bitrate_can_change_mid_stream() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let frames: Vec<Frame> = (0..6)
			.map(|i| Frame::new(at(i), Surface::rgba(&rgba, size).unwrap()))
			.collect();
		for (index, frame) in frames.iter().enumerate() {
			if index == 3 {
				backend.set_bitrate(250_000).expect("set the bitrate");
			}
			assert!(!backend.encode_all(frame, index == 0).expect("encode").is_empty());
		}
		assert_eq!(backend.encoder.config().bitrate.get(), 250_000);
	}

	/// A calm scene spends well under a generous bitrate, held there by the
	/// quantizer floor; a busy one is held to its bitrate, and to a lower one once
	/// `set_bitrate` moves it. One opening keyframe, so the seconds measured are
	/// rate control's alone. The busy rates leave room above what noise costs at
	/// the coarsest quantizer, which on VCN 4 is about 350 kbit/s in H.265 at this
	/// size. iHD's H.264 rate control lets single seconds of noise run a fifth over
	/// the bitrate (a seventh in CBR), so the peak bound is loose; radeonsi held
	/// these within 2%. Measured on Arrow Lake (iHD 26.1.2), an RX 9070 (Mesa
	/// 26.0.8, whose VCN 5 encodes no H.265 this narrow), and a Raphael iGPU
	/// (Mesa 26.3), whose H.264 spent 1.9 Mbit/s on the calm scene.
	#[test]
	fn quality_under_the_bitrate() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let at = |bps: u64| Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
				codec,
				join: std::time::Duration::from_secs(10),
				..config()
			};
			let Some(calm) = spend(&at(8_000_000), Scene::Calm, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			assert!(
				calm.mean < 8_000_000 / 3,
				"{codec:?}: a calm scene filled the bitrate: {calm:?}"
			);

			let busy = spend(&at(2_000_000), Scene::Busy, None).unwrap();
			assert!(busy.mean > 1_600_000, "{codec:?}: a busy scene fell short: {busy:?}");
			assert!(
				busy.peak <= 2_600_000,
				"{codec:?}: a busy scene broke the bitrate: {busy:?}"
			);

			let moved = spend(&at(2_000_000), Scene::Busy, Some(1_000_000)).unwrap();
			assert!(
				(800_000..=1_300_000).contains(&moved.peak),
				"{codec:?}: the bitrate did not follow set_bitrate: {moved:?}"
			);
		}
	}

	/// A still picture that turns to noise is held to the bitrate about as well
	/// as noise throughout: the first busy frames spend only what the still one
	/// left in the HRD buffer, so the worst second runs [`HRD_FRAMES`] frames
	/// over. radeonsi peaked at 2.18 to 2.24 Mbit/s here on an RX 9070 (Mesa
	/// 26.0.8 and 26.3) and a Radeon 610M (Mesa 26.3); FFmpeg's
	/// `{h264,hevc}_vaapi` with a second of buffer, as OBS sets it, peaked at
	/// 10.6 and 12.7 on the same switch. Wider than the test above, since VCN 5
	/// encodes no H.265 under 384 pixels wide.
	#[test]
	fn a_still_scene_turning_busy_holds_the_bitrate() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let config = Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(2_000_000)),
				codec,
				join: std::time::Duration::from_secs(10),
				..config_at(Size::new(640, 360))
			};
			let Some(waking) = spend(&config, Scene::Waking, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			assert!(
				waking.peak <= 2_600_000,
				"{codec:?}: a scene turning busy broke the bitrate: {waking:?}"
			);
		}
	}

	/// The configured bounds reach kodecs-vaapi's config, which every picture's
	/// rate control parameters read, and [`Applied`] names them: unset keeps
	/// kodecs-vaapi's 24-51, and a ceiling below that floor pulls it down. Skips
	/// without a VA-API H.264 encoder.
	#[test]
	fn the_qp_bounds_reach_the_encoder() {
		for (qp, expected) in [
			(Qp::default(), "QP 24-51"),
			(Qp::default().with_min(30), "QP 30-51"),
			(Qp::default().with_max(34), "QP 24-34"),
			(Qp::default().with_max(20), "QP 20-20"),
			(Qp::default().with_min(10).with_max(40), "QP 10-40"),
		] {
			let backend = match Vaapi::new(&Config { qp, ..config() }) {
				Ok(backend) => backend,
				Err(err) => {
					eprintln!("skipping: no VA-API H.264 encoder: {err}");
					return;
				}
			};
			let controls = backend.applied().controls;
			assert!(controls.contains(expected), "{qp:?}: {controls}");
		}
	}

	/// A ceiling of 0, which libva would read as none, is refused before any
	/// device opens.
	#[test]
	fn a_zero_qp_ceiling_is_refused() {
		let qp = Qp::default().with_max(0);
		let err = Vaapi::new(&Config { qp, ..config() }).err().expect("refused");
		assert!(matches!(err, Error::UnsupportedConfig(_)), "{err:?}");
	}

	/// A still, detailed picture's periodic keyframe is held to the HRD, a few
	/// frames of the bitrate; a ceiling keeps it sharp by spending past the
	/// bitrate instead. Skips a codec without a VA-API encoder.
	#[test]
	fn a_qp_ceiling_keeps_a_still_keyframe_sharp() {
		use super::super::test_util::still_keyframe;

		for codec in [Codec::H264, Codec::H265] {
			let at = |qp| Config {
				codec,
				qp,
				..config_at(Size::new(640, 360))
			};
			let Some((held, _)) = still_keyframe(&at(Qp::default())) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			let (sharp, _) = still_keyframe(&at(Qp::default().with_max(34))).unwrap();
			eprintln!("{codec:?} second keyframe: {held} bytes without a ceiling, {sharp} with QP 34");
			assert!(
				sharp > 2 * held,
				"{codec:?}: the ceiling did not sharpen the keyframe: {held} -> {sharp}"
			);
		}
	}

	/// The floor still holds a calm scene under a generous bitrate when a
	/// ceiling is set too. Skips a codec without a VA-API encoder.
	#[test]
	fn the_qp_floor_holds_under_a_ceiling() {
		use super::super::test_util::{Scene, spend};

		for codec in [Codec::H264, Codec::H265] {
			let at = |qp| Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(8_000_000)),
				codec,
				join: std::time::Duration::from_secs(10),
				qp,
				..config_at(Size::new(640, 360))
			};
			let Some(floored) = spend(&at(Qp::default().with_min(36).with_max(40)), Scene::Calm, None) else {
				eprintln!("skipping: no VA-API {codec:?} encoder");
				continue;
			};
			let unfloored = spend(&at(Qp::default().with_min(10).with_max(40)), Scene::Calm, None).unwrap();
			eprintln!("{codec:?} calm scene: {floored:?} with a floor of 36, {unfloored:?} with 10");
			assert!(
				unfloored.mean > floored.mean * 3 / 2,
				"{codec:?}: a floor of 36 {floored:?} against 10 {unfloored:?}"
			);
		}
	}

	/// A buffer the driver cannot import is encoded through the CPU, and its
	/// layout is not tried on the GPU again.
	#[test]
	fn a_refused_dmabuf_is_encoded_through_the_cpu() {
		let Some(mut backend) = backend() else { return };
		let size = Size::new(WIDTH, HEIGHT);
		let rgba = gradient_rgba(size);
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();
		let frames: Vec<Frame> = (0..3)
			.map(|i| {
				let buffer = vaapi::testing::unimportable_dmabuf(expected.clone());
				Frame::new(at(i), Surface::DmaBuf(buffer))
			})
			.collect();

		let decoded = round_trip(&mut backend, &frames);
		assert_eq!(backend.gpu_frames, 0);
		assert_eq!(backend.refused.len(), 1, "the refused layout is remembered once");
		for frame in decoded {
			assert_close(&frame, &expected, 8);
		}
	}

	/// A buffer the video processor cannot import is resized on the CPU, the
	/// same as without VA-API.
	#[test]
	fn a_refused_dmabuf_is_resized_on_the_cpu() {
		let size = Size::new(WIDTH, HEIGHT);
		let expected = I420::from_rgba_inferred(&gradient_rgba(size), size).unwrap();
		let buffer = vaapi::testing::unimportable_dmabuf(expected.clone());
		let half = Size::new(WIDTH / 2, HEIGHT / 2);
		let scaled = Frame::new(at(0), Surface::DmaBuf(buffer))
			.resize(half, &crate::resize::Config::default())
			.expect("resize");
		let Surface::I420(ref pixels) = scaled.surface else {
			panic!("a refused buffer came back on the GPU");
		};
		let reference = expected.resize(half).unwrap();
		assert_eq!(mae(pixels.y(), reference.y()), 0, "the CPU path is the CPU resize");
	}

	/// Rate control never drops a frame, even under a cap far below what fresh
	/// noise costs, and the report says so whatever was asked for.
	#[test]
	fn every_frame_comes_out_under_a_tight_cap() {
		use super::super::test_util::noise_units;

		for codec in [Codec::H264, Codec::H265] {
			for frame_drops in [FrameDrops::Allowed, FrameDrops::Never] {
				let config = Config {
					bitrate: Some(moq_net::bandwidth::Rate::from_bps(50_000)),
					codec,
					frame_drops,
					..config_at(Size::new(640, 480))
				};
				let Some((fed, units)) = noise_units(&config, 30) else {
					eprintln!("skipping: no VA-API {codec:?} encoder");
					continue;
				};
				assert_eq!(units, fed, "{codec:?} {frame_drops:?} dropped a frame");
				let applied = CrateEncoder::new(&config).unwrap().applied();
				assert_eq!(applied.frame_drops, FrameDrops::Never, "{codec:?} {frame_drops:?}");
			}
		}
	}

	/// The SPS names the color space the stream was configured with, read back
	/// out of the bitstream.
	#[test]
	fn the_sps_declares_the_color_space() {
		use super::super::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, declared_color};
		use crate::Color;

		// Opposite of the space `resolved_color` would infer from the size, so a
		// backend that ignores `Config::color` cannot pass.
		for (size, color, described) in [
			(Size::new(640, 480), Color::BT709, BT709_DESCRIBED),
			(Size::new(1920, 1080), Color::BT601, BT601_DESCRIBED),
		] {
			let config = Config {
				backend: EncodeBackend::Named(NAME.into()),
				color: Some(color),
				..Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap())
			};
			let Ok(mut backend) = Vaapi::new(&config) else {
				eprintln!("skipping: no VA-API H.264 encoder");
				return;
			};
			let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
			let frame = Frame::new(at(0), Surface::rgba(&rgba, size).unwrap());
			let encoded = backend.encode_all(&frame, true).unwrap();
			let annexb = &encoded.first().expect("a keyframe").payload;
			assert_eq!(declared_color(annexb), Some(described), "{size} SPS color description");
		}
	}
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod vaapi_gpu;

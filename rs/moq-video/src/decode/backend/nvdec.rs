//! Hardware H.264 / H.265 / AV1 decode via NVIDIA NVDEC (`kodecs-nvenc`'s safe
//! decoder).
//!
//! Linux only, behind the default-on `nvidia` feature. Everything is dlopen'd at
//! runtime, so the binary links on a GPU-less builder and a driverless host falls
//! back to the next decoder (see [`backend::open`](super::open)).
//!
//! Decoded 8-bit 4:2:0 frames come back as NV12 in CUDA device memory
//! ([`Surface::Cuda`]), which the NVENC encode backend then reads on the GPU: the
//! decode -> scale -> encode transcode path never touches the CPU. Scaling rides
//! the decoder itself: [`Config::scale_hint`](super::Config::scale_hint) maps to
//! cuvid's target size, so the hardware emits frames already at the output
//! resolution.
//!
//! The decoder tags each access unit with whole microseconds and hands them back
//! with its picture, so output frames are mapped back to the exact [`Timestamp`]
//! each access unit went in with, even across reordering.

use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use cudarc::driver::CudaContext;
use kodecs_nvenc::decode;
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Stream};
use crate::frame::{Surface, cuda};
use crate::gpu::record as gpu;
use crate::{Deinterlace, Error, Frame};

pub(crate) const NAME: &str = "nvdec";

/// A stream this GPU cannot decode is refused, and anything else is a fault.
// scan:allow(error-branch, edge): maps a backend's or library's error to ours
fn decode_err(error: decode::Error) -> Error {
	match error {
		decode::Error::Unsupported(reason) => Error::UnsupportedCodec(reason),
		decode::Error::Ended(error) => Error::CodecGone(format!("NVDEC could not restart after a drain: {error}")),
		error => Error::codec(anyhow::anyhow!("NVDEC: {error}")),
	}
}

/// How to decode `stream`, or `None` when this backend does not take its codec.
fn options(stream: &Stream, config: &super::Config) -> Option<decode::Config> {
	let mut options = decode::Config::new(match stream.codec {
		Codec::H264 => decode::Codec::H264,
		Codec::H265 => decode::Codec::H265,
		Codec::Av1 => decode::Codec::Av1,
		_ => return None,
	});
	let size = |size: crate::Size| kodecs_nvenc::cuda::Size::new(size.width, size.height);
	options.size = stream.size.map(size);
	options.scale = config.scale_hint.map(size);
	options.deinterlace = match config.deinterlace.for_stream(stream.interlaced) {
		Deinterlace::Auto => decode::Deinterlace::Auto,
		Deinterlace::Off => decode::Deinterlace::Off,
		Deinterlace::Always => decode::Deinterlace::Always,
	};
	options.pool = config.pool.as_ref().map(|pool| pool.nvdec().clone());
	Some(options)
}

/// The primary context of the device `config` names, the same one the NVENC backend uses,
/// so frames pass between them without a copy.
fn context(config: &super::Config) -> Result<Arc<CudaContext>, Error> {
	let ordinal = cuda::ordinal(&config.device)?.unwrap_or(0);
	kodecs_nvenc::cuda::open(ordinal)
		.map_err(|e| Error::codec(anyhow::anyhow!("NVDEC unavailable: CUDA device {ordinal}: {e}")))
}

/// Create an idle decoder in `pool` for a stream of `codec` opened with `config`. Does nothing
/// when no such stream would take one here: the codec does not pool, the device is not
/// NVIDIA's, or this host has no NVIDIA driver.
pub(crate) fn prewarm(pool: &decode::Pool, codec: Codec, config: &super::Config) -> Result<(), Error> {
	let Some(options) = options(&codec.into(), config) else {
		return Ok(());
	};
	// As backend selection does, which passes over NVDEC for a device of another kind.
	if !config.device.takes(crate::device::Drives::Nvidia)? {
		return Ok(());
	}
	if !cuda::driver_present() || kodecs_nvenc::cuvid::Api::get().is_err() {
		return Ok(());
	}
	pool.prewarm(&context(config)?, &options).map_err(decode_err)?;
	Ok(())
}

pub(crate) struct Nvdec {
	decoder: decode::Decoder,
	frames: cuda::Frames,
	/// Access units the decoder has taken, for the timestamp to give their
	/// pictures: it carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures given their timestamps, waiting for `receive`.
	ready: VecDeque<super::Picture>,
	gpu: gpu::Session,
}

impl Nvdec {
	pub(crate) fn open(stream: &Stream, config: &super::Config) -> Result<Box<dyn Backend>, Error> {
		let codec = stream.codec;
		let Some(options) = options(stream, config) else {
			return Err(Error::codec(anyhow::anyhow!(
				"NVDEC {} decode is not wired",
				codec.label()
			)));
		};
		let ctx = context(config)?;
		let gpu = gpu::Context::open(gpu::Identity::Uuid(cuda::uuid(ctx.cu_device())?));
		let decoder = decode::Decoder::open(&ctx, &options).map_err(decode_err)?;
		tracing::info!(decoder = NAME, codec = ?codec, resize = ?config.scale_hint, "opened video decoder");
		Ok(Box::new(Self {
			decoder,
			frames: cuda::Frames::new(&ctx),
			submitted: Submitted::new(codec),
			ready: VecDeque::new(),
			gpu: gpu.session(gpu::Role::Decoder),
		}))
	}

	/// Give every picture the decoder readied its access unit's timestamp.
	fn collect(&mut self) -> Result<(), Error> {
		while let Some(picture) = self.decoder.receive() {
			self.gpu.worked();
			let timestamp = self.submitted.restore(picture.timestamp)?;
			self.ready.push_back(super::Picture {
				frame: Frame::new(timestamp, Surface::Cuda(self.frames.wrap(picture.buffer))),
				scan: super::Scan::Handled,
			});
		}
		Ok(())
	}
}

impl Backend for Nvdec {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let key = self.submitted.key(timestamp)?;
		self.submitted.remember(key, timestamp, &access_unit, keyframe);
		if let Err(error) = self.decoder.decode(&access_unit, key) {
			self.submitted.forget(key);
			return Err(decode_err(error));
		}
		self.collect()
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		let flushed = self.decoder.flush().map_err(decode_err);
		// Before the clear, which counts whatever has no picture by now as undecoded.
		let collected = self.collect();
		self.submitted.clear();
		flushed.and(collected)
	}

	fn undecoded(&mut self) -> u64 {
		self.submitted.undecoded()
	}

	fn name(&self) -> &str {
		NAME
	}
}

#[cfg(test)]
#[test]
fn missing_driver_errors_instead_of_panicking() {
	if kodecs_nvenc::cuda::open(0).is_ok() {
		return;
	}
	assert!(Nvdec::open(&Codec::H264.into(), &crate::decode::Config::new()).is_err());
}

#[cfg(test)]
mod nvidia;

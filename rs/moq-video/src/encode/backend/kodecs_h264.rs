//! Pure-Rust H.264 software encoder backend.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroUsize};
use std::thread::available_parallelism;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::Instant;
use kodecs_h264::{Encoder, PlaneRef, encode::Rate};

use super::super::encoder::{Applied, Config, FrameDrops, Preset};
use super::{Backend, Encoded};
use crate::{Error, Frame, FrameRate};

pub(crate) const NAME: &str = "kodecs-h264";

/// The pixels per second given to each encoding thread: one covers 720p30 and two cover 1080p30,
/// with room for a height padded to whole macroblocks.
const PIXEL_RATE_PER_THREAD: u128 = 32_000_000;

/// The threads to encode on: as many as the pixel rate calls for, up to `available`. Taking every
/// core instead would starve the other encoders a publisher runs at once.
fn threads(width: u32, height: u32, framerate: FrameRate, available: NonZeroUsize) -> NonZeroUsize {
	let pixels = u128::from(width) * u128::from(height) * u128::from(framerate.numerator());
	let wanted = pixels.div_ceil(PIXEL_RATE_PER_THREAD * u128::from(framerate.denominator()));
	NonZeroUsize::new(usize::try_from(wanted).unwrap_or(usize::MAX))
		.unwrap_or(NonZeroUsize::MIN)
		.min(available)
}

pub(crate) struct KodecsH264 {
	encoder: Encoder,
	/// The threads each frame is encoded on.
	threads: NonZeroUsize,
	ready: VecDeque<Encoded>,
	applied: Applied,
	/// How long each frame may take before the encoder falls behind real time.
	frame_interval: Duration,
	/// The slow-encode warning has fired; it does so once per encoder.
	warned_slow: bool,
}

#[cfg(test)]
mod test;

impl KodecsH264 {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let available = available_parallelism().unwrap_or(NonZeroUsize::MIN);
		Ok(Box::new(Self::new(config, available)?))
	}

	/// Encode on at most `available` threads.
	fn new(config: &Config, available: NonZeroUsize) -> Result<Self, Error> {
		if config.codec != super::super::encoder::Codec::H264 {
			return Err(Error::UnsupportedCodec("kodecs-h264 only supports H.264".into()));
		}
		config.qp.validate()?;
		if config.qp.min.is_some() || config.qp.max.is_some() {
			return Err(Error::UnsupportedConfig(
				"kodecs-h264 does not support explicit QP bounds".into(),
			));
		}
		let rate = NonZeroU32::new(config.resolved_bitrate().as_bps().min(u32::MAX as u64) as u32)
			.ok_or_else(|| Error::UnsupportedConfig("H.264 bitrate must be non-zero".into()))?;
		let fps = (config.framerate.numerator(), config.framerate.denominator());
		let mut codec = kodecs_h264::encode::Config::new(config.width, config.height, fps);
		codec.rate = Rate::Variable { bitrate: rate };
		let threads = threads(config.width, config.height, config.framerate, available);
		codec.threads = threads;
		let encoder = Encoder::new(codec).map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 init: {e}")))?;
		let requested = config.preset;
		Ok(Self {
			encoder,
			threads,
			ready: VecDeque::new(),
			// kodecs-h264 is synchronous, IP-only, and emits one access unit per
			// submitted frame. It has no effort control, so report the effective
			// low-latency behavior while retaining the requested preset in controls.
			applied: Applied::new(
				Preset::LowLatency,
				format!("Constrained Baseline, variable bitrate, {requested:?} requested"),
			)
			.with_frame_drops(FrameDrops::Never),
			frame_interval: config.framerate.interval(),
			warned_slow: false,
		})
	}

	/// Encode `frame`, timing the codec on `now`.
	fn encode_timed(&mut self, frame: &Frame, cut: bool, now: impl Fn() -> Instant) -> Result<(), Error> {
		let i420 = frame.surface.to_i420()?;
		let planes = [
			PlaneRef {
				data: i420.y(),
				stride: i420.width() as usize,
				width: i420.width() as usize,
				height: i420.height() as usize,
			},
			PlaneRef {
				data: i420.u(),
				stride: (i420.width() / 2) as usize,
				width: (i420.width() / 2) as usize,
				height: (i420.height() / 2) as usize,
			},
			PlaneRef {
				data: i420.v(),
				stride: (i420.width() / 2) as usize,
				width: (i420.width() / 2) as usize,
				height: (i420.height() / 2) as usize,
			},
		];
		let mut output = Vec::new();
		let started = now();
		self.encoder
			.encode(planes, cut, &mut output)
			.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 encode: {e}")))?;
		let elapsed = now().saturating_duration_since(started);
		if elapsed > self.frame_interval && !self.warned_slow {
			self.warned_slow = true;
			tracing::warn!(
				?elapsed,
				frame_interval = ?self.frame_interval,
				width = i420.width(),
				height = i420.height(),
				threads = self.threads,
				"kodecs-h264 software encoding is slower than real time; use a smaller size, a hardware encoder, or a build with the `openh264` feature"
			);
		}
		let keyframe = super::keyframe_unit(super::super::encoder::Codec::H264, &output);
		if !output.is_empty() {
			self.ready
				.push_back(Encoded::new(frame.timestamp, Bytes::from(output), keyframe));
		}
		Ok(())
	}
}

impl Backend for KodecsH264 {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		self.encode_timed(frame, cut, Instant::now)
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}
	fn flush(&mut self) -> Result<(), Error> {
		Ok(())
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		let bitrate = NonZeroU32::new(bitrate.min(u32::MAX as u64) as u32)
			.ok_or_else(|| Error::UnsupportedConfig("H.264 bitrate must be non-zero".into()))?;
		self.encoder
			.set_rate(Rate::Variable { bitrate })
			.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 set bitrate: {e}")))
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

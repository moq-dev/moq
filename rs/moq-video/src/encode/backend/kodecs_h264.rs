//! Pure-Rust H.264 software encoder backend.

use std::collections::VecDeque;
use std::num::NonZeroU32;

use bytes::Bytes;
use kodecs_h264::{Encoder, PlaneRef, encode::Rate};

use super::super::encoder::{Applied, Config, Preset};
use super::{Backend, Encoded};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "kodecs-h264";

pub(crate) struct KodecsH264 {
	encoder: Encoder,
	ready: VecDeque<Encoded>,
	applied: Applied,
}

impl KodecsH264 {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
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
		let encoder = Encoder::new(codec).map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 init: {e}")))?;
		let preset = match config.preset {
			Preset::LowLatency => Preset::LowLatency,
			_ => Preset::Balanced,
		};
		Ok(Box::new(Self {
			encoder,
			ready: VecDeque::new(),
			// kodecs-h264 has no preset control, and its synchronous encoder emits
			// one access unit for every submitted frame. Report those facts rather
			// than claiming a requested preset or a policy-dependent drop mode.
			applied: Applied {
				preset: None,
				controls: format!("Constrained Baseline, variable bitrate, {preset:?} requested"),
				cut: false,
				frame_drops: super::super::encoder::FrameDrops::Never,
			},
		}))
	}
}

impl Backend for KodecsH264 {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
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
		self.encoder
			.encode(planes, cut, &mut output)
			.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 encode: {e}")))?;
		let keyframe = super::keyframe_annexb(super::super::encoder::Codec::H264, &output);
		if !output.is_empty() {
			self.ready
				.push_back(Encoded::new(frame.timestamp, Bytes::from(output), keyframe));
		}
		Ok(())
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

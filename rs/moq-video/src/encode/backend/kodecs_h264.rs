//! Pure-Rust H.264 software encoder backend.

use std::collections::VecDeque;
use std::num::NonZeroU32;

use bytes::Bytes;
use kodecs_h264::{Encoder, PlaneRef, encode::Rate};

use super::super::encoder::{Applied, Config, FrameDrops, Preset};
use super::{Backend, Encoded};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "kodecs-h264";

pub(crate) struct KodecsH264 {
	encoder: Encoder,
	ready: VecDeque<Encoded>,
	applied: Applied,
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::frame::{I420, Surface};

	fn config() -> Config {
		Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(3_000_000)),
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		}
	}

	fn frame(index: u64) -> Frame {
		let size = crate::Size::new(320, 240);
		let luma = (0..(size.width * size.height) as usize)
			.map(|pixel| (pixel as u64 / 17 + index * 29) as u8)
			.collect::<Vec<_>>();
		let chroma = (0..(size.width * size.height / 4) as usize)
			.map(|pixel| (pixel as u64 * 3 + index * 47) as u8)
			.collect::<Vec<_>>();
		let mut data = luma;
		data.extend(&chroma);
		data.extend(&chroma);
		let image = I420::new(size, data).unwrap();
		Frame::new(
			moq_net::Timestamp::from_micros(index * 33_333).unwrap(),
			Surface::I420(image),
		)
	}

	#[test]
	fn bitrate_drop_and_recovery_keep_the_encoder_and_gop() {
		let mut encoder = KodecsH264::open(&config()).unwrap();
		let mut control = KodecsH264::open(&config()).unwrap();
		let encode = |encoder: &mut dyn Backend, frame: &Frame, cut| {
			encoder.encode(frame, cut).unwrap();
			encoder.receive_all().unwrap()
		};
		let rate = config().resolved_bitrate().as_bps();
		let mut control_bytes = Vec::new();
		let mut changed_bytes = Vec::new();
		for index in 0..60 {
			let picture = frame(index);
			control_bytes.extend(
				encode(control.as_mut(), &picture, index == 0)
					.into_iter()
					.map(|f| f.payload.len()),
			);
			if index == 5 {
				encoder.set_bitrate(rate).unwrap();
			}
			if index == 15 {
				encoder.set_bitrate(rate / 4).unwrap();
			}
			if index == 45 {
				encoder.set_bitrate(rate).unwrap();
			}
			changed_bytes.extend(
				encode(encoder.as_mut(), &picture, index == 0)
					.into_iter()
					.map(|f| f.payload.len()),
			);
		}
		assert_eq!(
			&changed_bytes[..5],
			&control_bytes[..5],
			"a no-op retune changed output"
		);
		let control_drop: usize = control_bytes[20..40].iter().sum();
		let changed_drop: usize = changed_bytes[20..40].iter().sum();
		assert!(
			changed_drop < control_drop,
			"bitrate drop had no effect: {changed_drop} >= {control_drop}"
		);
		let changed_recovery: usize = changed_bytes[45..60].iter().sum();
		assert!(
			changed_recovery * 20 > changed_drop * 15,
			"bitrate recovery did not produce larger pictures on average"
		);
	}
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
		let requested = config.preset;
		Ok(Box::new(Self {
			encoder,
			ready: VecDeque::new(),
			// kodecs-h264 is synchronous, IP-only, and emits one access unit per
			// submitted frame. It has no effort control, so report the effective
			// low-latency behavior while retaining the requested preset in controls.
			applied: Applied::new(
				Preset::LowLatency,
				format!("Constrained Baseline, variable bitrate, {requested:?} requested"),
			)
			.with_frame_drops(FrameDrops::Never),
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

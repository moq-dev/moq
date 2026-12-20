//! Pure-Rust H.264 software decoder backend.

use std::collections::VecDeque;

use bytes::Bytes;
use kodecs_h264::Decoder;
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Picture, Stream};
use crate::frame::{I420, Surface};
use crate::{Error, Frame, Size};

pub(crate) const NAME: &str = "kodecs-h264";

pub(crate) struct KodecsH264 {
	decoder: Decoder,
	ready: VecDeque<Frame>,
	submitted: Submitted,
}

impl KodecsH264 {
	pub(crate) fn configuration(stream: &Stream) -> Result<(), Error> {
		if stream.codec != Codec::H264 || stream.interlaced {
			return Err(Error::UnsupportedCodec(format!("{NAME} requires progressive H.264")));
		}
		if let Some(profile) = stream.h264_profile
			&& !matches!(profile, 66 | 77 | 88 | 100)
		{
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} supports 8-bit 4:2:0 H.264 through High profile"
			)));
		}
		Ok(())
	}
	pub(crate) fn open(stream: &Stream, _config: &Config) -> Result<Box<dyn Backend>, Error> {
		Self::configuration(stream)?;
		Ok(Box::new(Self {
			decoder: Decoder::new(),
			ready: VecDeque::new(),
			submitted: Submitted::default(),
		}))
	}
	fn collect(&mut self, current: Option<u64>) -> Result<bool, Error> {
		let mut collected_current = false;
		while let Some(picture) = self.decoder.next_picture() {
			let tag = picture.tag();
			collected_current |= Some(tag) == current;
			let timestamp = self.submitted.restore(tag)?;
			let planes = [picture.plane(0), picture.plane(1), picture.plane(2)];
			let size = Size::new(planes[0].width as u32, planes[0].height as u32);
			let packed = |plane: kodecs_h264::PlaneRef<'_>| {
				let mut packed = Vec::with_capacity(plane.width * plane.height);
				for row in 0..plane.height {
					let start = row * plane.stride;
					packed.extend_from_slice(&plane.data[start..start + plane.width]);
				}
				packed
			};
			let mut data = packed(planes[0]);
			data.extend(packed(planes[1]));
			data.extend(packed(planes[2]));
			let image = I420::new(size, data)?;
			self.ready.push_back(Frame::new(timestamp, Surface::I420(image)));
		}
		Ok(collected_current)
	}
}

impl Backend for KodecsH264 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
		let tag = self.submitted.key(timestamp)?;
		let mut input = access_unit.as_ref();
		let mut accepted_slice = false;
		let refusal = loop {
			let nal = match kodecs_h264::split_annex_b(&mut input, usize::MAX) {
				Ok(Some(nal)) => nal,
				Ok(None) => break None,
				Err(error) => break Some(error),
			};
			let slice = nal.first().is_some_and(|header| matches!(header & 0x1f, 1 | 5));
			// The last macroblock can complete a picture before finish_with checks
			// trailing bits. Even on error its tag may come back only at flush.
			if slice && !accepted_slice {
				self.submitted.remember(tag, timestamp);
			}
			if let Err(error) = self.decoder.unit(tag).finish_with(nal) {
				break Some(error);
			}
			accepted_slice |= slice;
		};
		let emitted = self.collect(Some(tag))?;
		if !accepted_slice && !emitted {
			return Err(Error::codec(match refusal {
				Some(error) => anyhow::anyhow!("kodecs-h264 decode: {error}"),
				None => anyhow::anyhow!("kodecs-h264 accepted no picture slices"),
			}));
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}
	fn flush(&mut self) -> Result<(), Error> {
		// Even an incomplete final picture releases the complete pictures before it.
		let flushed = self.decoder.flush();
		self.collect(None)?;
		self.submitted.clear();
		flushed.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 flush: {e}")))
	}

	fn name(&self) -> &str {
		NAME
	}
}

//! Pure-Rust H.264 software decoder backend.

use std::collections::VecDeque;

use bytes::Bytes;
use kodecs_h264::Decoder;
use moq_net::Timestamp;

use super::{Backend, Codec, Config, Picture, Stream};
use crate::frame::{I420, Surface};
use crate::{Error, Frame, Size};

pub(crate) const NAME: &str = "kodecs-h264";

pub(crate) struct KodecsH264 {
	decoder: Decoder,
	ready: VecDeque<Frame>,
	tag: u64,
	pending: VecDeque<(u64, Timestamp)>,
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
			tag: 0,
			pending: VecDeque::new(),
		}))
	}
	fn collect(&mut self, fallback: Timestamp) -> Result<(), Error> {
		while let Some(picture) = self.decoder.next_picture() {
			let picture_tag = picture.tag();
			let timestamp = self
				.pending
				.iter()
				.find(|(tag, _)| *tag == picture_tag)
				.map(|(_, time)| *time)
				.unwrap_or(fallback);
			let planes = [picture.plane(0), picture.plane(1), picture.plane(2)];
			let size = Size::new(planes[0].width as u32, planes[0].height as u32);
			let image = I420::from_planes(
				planes[0].data,
				planes[1].data,
				planes[2].data,
				planes[0].stride,
				planes[1].stride,
				size,
			)?;
			self.ready.push_back(Frame::new(timestamp, Surface::I420(image)));
			if let Some(index) = self.pending.iter().position(|(tag, _)| *tag == picture_tag) {
				self.pending.remove(index);
			}
		}
		Ok(())
	}
}

impl Backend for KodecsH264 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
		let tag = self.tag;
		self.tag = self.tag.wrapping_add(1);
		self.pending.push_back((tag, timestamp));
		if self.pending.len() > 32 {
			self.pending.pop_front();
		}
		let mut input = access_unit.as_ref();
		while let Some(nal) = kodecs_h264::split_annex_b(&mut input, usize::MAX)
			.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 split: {e}")))?
		{
			self.decoder
				.unit(tag)
				.finish_with(nal)
				.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 decode: {e}")))?;
		}
		self.collect(timestamp)
	}
	fn receive(&mut self) -> Result<Option<Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}
	fn flush(&mut self) -> Result<(), Error> {
		self.decoder
			.flush()
			.map_err(|e| Error::codec(anyhow::anyhow!("kodecs-h264 flush: {e}")))?;
		let fallback = self
			.pending
			.back()
			.map(|(_, timestamp)| *timestamp)
			.unwrap_or_else(|| Timestamp::from_micros(0).expect("zero timestamp is valid"));
		self.collect(fallback)?;
		self.pending.clear();
		Ok(())
	}
	fn name(&self) -> &str {
		NAME
	}
}

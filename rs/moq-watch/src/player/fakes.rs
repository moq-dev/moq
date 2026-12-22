use super::*;
use hang::catalog::VideoConfig;

/// Decoders that picture each frame at once, whatever it carries.
#[derive(Clone, Copy)]
pub(crate) struct Fakes;

impl Decoders for Fakes {
	type Decoder = Passthrough;

	async fn open(&self, _: &VideoConfig, _: &moq_video::decode::Config) -> anyhow::Result<Passthrough> {
		Ok(Passthrough::default())
	}
}

/// A codec that pictures each frame at once as a grey square, whatever it carries.
#[derive(Default)]
pub(crate) struct Passthrough(Option<moq_video::Frame>);

impl crate::video::Decoder for Passthrough {
	async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
		self.0 = Some(moq_video::Frame::new(
			frame.timestamp,
			moq_video::Surface::rgba(&[128; 16 * 16 * 4], moq_video::Size::new(16, 16))?,
		));
		Ok(())
	}

	async fn flush(&mut self) -> anyhow::Result<()> {
		Ok(())
	}

	fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
		Ok(self.0.take())
	}
}

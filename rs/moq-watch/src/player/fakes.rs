use super::*;
use hang::catalog::VideoConfig;

/// Decoders that picture each frame at once at the rendition's coded size, whatever it carries.
#[derive(Clone, Copy)]
pub(crate) struct Fakes;

impl Decoders for Fakes {
	type Decoder = Passthrough;

	async fn open(&self, catalog: &VideoConfig, _: &moq_video::decode::Config) -> anyhow::Result<Passthrough> {
		let mut decoder = Passthrough::default();
		if let Some((width, height)) = catalog.coded_width.zip(catalog.coded_height) {
			decoder.size = moq_video::Size::new(width, height);
		}
		Ok(decoder)
	}
}

/// A codec that pictures each frame at once in grey, whatever it carries.
pub(crate) struct Passthrough {
	size: moq_video::Size,
	picture: Option<moq_video::Frame>,
}

/// For a rendition of unknown size.
impl Default for Passthrough {
	fn default() -> Self {
		Self {
			size: moq_video::Size::new(16, 16),
			picture: None,
		}
	}
}

impl crate::video::Decoder for Passthrough {
	async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
		let grey = moq_video::I420::new(self.size, vec![128; moq_video::I420::len(self.size)?])?;
		self.picture = Some(moq_video::Frame::new(frame.timestamp, moq_video::Surface::I420(grey)));
		Ok(())
	}

	async fn flush(&mut self) -> anyhow::Result<()> {
		Ok(())
	}

	fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
		Ok(self.picture.take())
	}
}

//! VP8 bridge.
//!
//! str0m hands us complete VP8 frames, which is exactly the raw shape that
//! [`moq_mux::codec::vp8::Import`] consumes. The shared importer parses keyframes
//! so the catalog carries the encoded dimensions and stays in sync if they change.

use crate::{Result, codec};

/// Bridges str0m VP8 frames into a MoQ VP8 track.
pub struct Bridge {
	import: codec::DeferredVideo<moq_mux::codec::vp8::Import>,
}

impl Bridge {
	/// Publish a `.vp8` track on `broadcast`, adding the catalog rendition once config is known.
	pub fn new(broadcast: moq_net::broadcast::Producer, catalog: moq_mux::catalog::Producer) -> Result<Self> {
		let import = codec::DeferredVideo::new(broadcast, catalog, ".vp8")?;
		Ok(Self { import })
	}
}

impl codec::Bridge for Bridge {
	fn push(&mut self, frame: codec::Frame) -> Result<()> {
		let pts = moq_net::Timestamp::from_micros(frame.timestamp_us).map_err(moq_mux::Error::from)?;
		self.import.decode(frame.payload, pts)
	}

	fn discontinuity(&mut self) -> Result<()> {
		self.import.discontinuity()
	}

	fn finish(self: Box<Self>) -> Result<codec::Finished> {
		Ok(Box::new(self.import.finish()?))
	}
}

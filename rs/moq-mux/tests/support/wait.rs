//! Helpers shared by the `wait` tests here and the private ones in `src/catalog/wait_test.rs`.

use ::hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use moq_mux::catalog::hang::{Catalog, Wire};
use moq_mux::catalog::{Config, Consumer, Producer, Stream};
use moq_mux::container::{Frame, Kind};
use std::task::Poll;
use std::time::Duration;

pub(crate) type Video = moq_mux::container::Producer<Wire, VideoConfig>;

pub(crate) type Audio = moq_mux::container::Producer<Wire, AudioConfig>;

/// Longer than any track here takes to measure.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Test {
	pub(crate) broadcast: moq_net::broadcast::Producer,
	pub(crate) catalog: Producer,
	pub(crate) consumer: Consumer,
}

impl Test {
	pub(crate) fn new(wait: Option<Duration>) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default().with_estimate_wait(wait)).unwrap();
		let consumer = catalog.consume().unwrap();
		Self {
			broadcast,
			catalog,
			consumer,
		}
	}

	pub(crate) fn track(&mut self, name: &str) -> moq_net::track::Producer {
		let info = self.catalog.track_info(0);
		self.broadcast.create_track(name, info).unwrap()
	}

	pub(crate) fn video(&mut self, config: VideoConfig) -> Video {
		let track = self.track("video");
		let reserved = self.catalog.reserve();
		reserved.video(track, Wire::legacy(Kind::Video), config).unwrap()
	}

	pub(crate) fn audio(&mut self) -> Audio {
		let track = self.track("audio");
		let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		let reserved = self.catalog.reserve();
		reserved.audio(track, Wire::legacy(Kind::Audio), config).unwrap()
	}

	/// The next catalog on the wire.
	pub(crate) fn published(&mut self) -> Option<Catalog> {
		match self.consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(next) => next.unwrap().map(|next| next.value),
			Poll::Pending => None,
		}
	}
}

pub(crate) fn vp8() -> VideoConfig {
	VideoConfig::new(VideoCodec::VP8)
}

/// Write `frames` of 25 fps video in groups of ten, from frame `start`, 1000 bytes each.
pub(crate) fn write<R: Clone + Send + 'static>(
	track: &mut moq_mux::container::Producer<Wire, R>,
	frames: std::ops::Range<u64>,
) {
	for frame in frames {
		track
			.write({
				let mut value = Frame::new(
					moq_net::Timestamp::from_millis(frame * 40).unwrap(),
					bytes::Bytes::from_static(&[0; 1000]),
				);
				value.keyframe = frame % 10 == 0;
				value
			})
			.unwrap();
	}
}

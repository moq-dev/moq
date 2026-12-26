//! Helpers shared by the `h264_import` tests here and the private ones in `src/codec/h264/import_test.rs`.

use super::h264::PPS;
use ::hang::catalog::VideoConfig;
use bytes::BytesMut;
use moq_mux::catalog::{CatalogFormat, Consumer, Stream};
use moq_mux::codec::h264::{Import, Split};

/// An importer whose catalog stays open to read. The mocked clock starts at 10 s.
pub(crate) struct Case {
	pub(crate) import: Import,
	pub(crate) split: Split,
	pub(crate) broadcast: moq_net::broadcast::Producer,
}

impl Case {
	pub(crate) fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let reserved = catalog.reserve();
		Self::open(broadcast, reserved)
	}

	pub(crate) fn open(broadcast: moq_net::broadcast::Producer, reserved: moq_mux::catalog::Reserved) -> Self {
		let track = broadcast
			.create_track("video", hang::container::track_info(::hang::catalog::PRIORITY.video))
			.unwrap();
		Self {
			import: Import::new(track, reserved, Default::default()).unwrap(),
			split: Split::new(),
			broadcast,
		}
	}

	/// Import a keyframe under `sps` at `ms`.
	pub(crate) fn keyframe(&mut self, ms: u64, sps: &[u8]) {
		let mut annexb = BytesMut::new();
		for nal in [sps, PPS, &[0x65, 0x88, 0x84, 0x21]] {
			annexb.extend_from_slice(&[0, 0, 0, 1]);
			annexb.extend_from_slice(nal);
		}
		let pts = moq_net::Timestamp::from_millis(ms).unwrap();
		let mut frames = self.split.decode(&annexb, pts).unwrap();
		frames.extend(self.split.flush(pts).unwrap());
		self.import.decode(frames).unwrap();
	}

	/// When each catalog took effect, in milliseconds, and what `read` says of the track there.
	pub(crate) async fn history<T>(&self, read: impl Fn(&VideoConfig) -> T) -> Vec<(u64, T)> {
		let broadcast = self.broadcast.consume();
		let mut catalog = Consumer::<()>::history(&broadcast, CatalogFormat::Hang).await.unwrap();
		let mut history = Vec::new();
		while let std::task::Poll::Ready(next) = catalog.poll_next(&kio::Waiter::noop()) {
			let next = next.unwrap().expect("a live catalog");
			for config in next.value.video.renditions.values() {
				history.push((next.at.as_millis().unwrap() as u64, read(config)));
			}
		}
		history
	}
}

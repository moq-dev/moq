//! When an imported H.264 track's catalog changes take effect.

use std::time::Duration;

use bytes::BytesMut;
use hang::catalog::VideoConfig;

use super::fixtures::{PPS, SPS_ANAMORPHIC, SPS_BT709};
use super::{Import, Split};
use crate::catalog::{CatalogFormat, Consumer, Stream};

/// An importer whose catalog stays open to read. The mocked clock starts at 10 s.
struct Case {
	import: Import,
	split: Split,
	broadcast: moq_net::broadcast::Producer,
}

impl Case {
	fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let reserved = catalog.reserve();
		Self::open(broadcast, reserved)
	}

	/// A track joining a catalog that lists audio from 15 s, guessed to start at `guess`.
	fn joining(guess: u64) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let list = |catalog: &mut hang::Catalog| {
			catalog.audio.renditions.insert("audio".into(), config);
		};
		let millis = |ms| moq_net::Timestamp::from_millis(ms).unwrap();
		catalog.mutate(list, millis(15_000)).unwrap();
		let reserved = catalog.reserve().starting(millis(guess));
		Self::open(broadcast, reserved)
	}

	fn open(broadcast: moq_net::broadcast::Producer, reserved: crate::catalog::Reserved) -> Self {
		let track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		Self {
			import: Import::new(track, reserved, Default::default()).unwrap(),
			split: Split::new(),
			broadcast,
		}
	}

	/// Import a keyframe under `sps` at `ms`.
	fn keyframe(&mut self, ms: u64, sps: &[u8]) {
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
	async fn history<T>(&self, read: impl Fn(&VideoConfig) -> T) -> Vec<(u64, T)> {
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

/// A file imported faster than it plays changes resolution at its own time, not at the wall clock's.
#[tokio::test(start_paused = true)]
async fn a_resolution_change_is_stamped_at_its_media_time() {
	let mut case = Case::new();
	for second in 10..30 {
		let sps = if second < 20 { SPS_ANAMORPHIC } else { SPS_BT709 };
		case.keyframe(second * 1_000, sps);
	}
	let mut sizes = case.history(|config| (config.coded_width, config.coded_height)).await;
	sizes.dedup_by_key(|(_, size)| *size);
	let [(_, before), (at, after)] = sizes[..] else {
		panic!("{sizes:?}");
	};
	assert_ne!(before, after);
	assert_eq!(at, 20_000, "{sizes:?}");
}

/// A track is disabled right past its last frame, and enabled again when it is rather than there.
#[tokio::test(start_paused = true)]
async fn a_pause_lasts_until_the_track_is_enabled() {
	let mut case = Case::new();
	for second in 10..15 {
		case.keyframe(second * 1_000, SPS_BT709);
		tokio::time::advance(Duration::from_secs(1)).await;
	}
	case.import.set_enabled(false).unwrap();
	tokio::time::advance(Duration::from_secs(10)).await;
	case.import.set_enabled(true).unwrap();
	case.keyframe(25_000, SPS_BT709);

	let mut enabled = case.history(|config| config.enabled).await;
	enabled.dedup_by_key(|(_, enabled)| *enabled);
	let [(_, true), (paused, false), (resumed, true)] = enabled[..] else {
		panic!("{enabled:?}");
	};
	assert_eq!((paused, resumed), (14_001, 25_000), "{enabled:?}");
}

/// A track is listed from its first keyframe, even one a little before where it was expected.
#[tokio::test(start_paused = true)]
async fn a_track_is_listed_from_its_first_keyframe() {
	let mut case = Case::joining(20_000);
	case.keyframe(19_950, SPS_BT709);
	let listed = case.history(|_| ()).await;
	assert_eq!(listed[0].0, 19_950, "{listed:?}");
}

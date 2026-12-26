//! When an imported H.264 track's catalog changes take effect.

pub(crate) use crate::test_support::h264_import::*;

use super::fixtures::SPS_BT709;

impl Case {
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
}

/// A track is listed from its first keyframe, even one a little before where it was expected.
#[tokio::test(start_paused = true)]
async fn a_track_is_listed_from_its_first_keyframe() {
	let mut case = Case::joining(20_000);
	case.keyframe(19_950, SPS_BT709);
	let listed = case.history(|_| ()).await;
	assert_eq!(listed[0].0, 19_950, "{listed:?}");
}

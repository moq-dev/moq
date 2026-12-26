//! When an imported H.264 track's catalog changes take effect.

use crate::support::h264::{SPS_ANAMORPHIC, SPS_BT709};
use crate::support::h264_import::*;
use std::time::Duration;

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

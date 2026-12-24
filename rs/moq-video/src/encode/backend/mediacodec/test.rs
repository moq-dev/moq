//! Runs only on a device (`just rs android-test`), as `AMediaFormat` is the NDK's.
//! Host-runnable logic and its tests live in `crate::mediacodec`.

use super::*;

/// The format asks for exactly the bounds the config sets, a floor of 0
/// under a ceiling alone, and none when it sets none, so the codec keeps
/// its own.
#[test]
fn the_qp_bounds_reach_the_format() {
	for qp in [
		Qp::default(),
		Qp::default().with_min(24),
		Qp::default().with_max(34),
		Qp::default().with_min(24).with_max(34),
	] {
		let config = Config {
			qp,
			..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let format = encoder_format(&config, MIME_H264).unwrap();
		let floor = qp.min.or(qp.max.map(|_| 0));
		assert_eq!(format.i32(KEY_VIDEO_QP_MIN), floor.map(i32::from), "{qp:?}");
		assert_eq!(format.i32(KEY_VIDEO_QP_MAX), qp.max.map(i32::from), "{qp:?}");
	}
}

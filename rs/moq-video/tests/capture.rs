//! Exercise the public API without opening a device or running a platform event loop.
#![cfg(any(feature = "capture-camera", feature = "capture-screen"))]

use std::future::Future;

use futures_util::FutureExt;
use moq_video::{Error, capture, encode};

fn unsupported<T>(request: impl Future<Output = Result<T, Error>>) {
	let result = request.now_or_never().expect("a disabled source needs no device I/O");
	let error = result.err().expect("a disabled source must fail");
	assert_eq!(
		std::mem::discriminant(&error),
		std::mem::discriminant(&Error::Unsupported(String::new())),
		"{error}"
	);
}

#[test]
fn capture_features_keep_the_same_api() {
	let mut config = encode::Capture::new(capture::Config::default()).capture;
	assert_eq!(config.source, capture::Source::Camera(None));
	if !cfg!(feature = "capture-camera") {
		unsupported(capture::cameras());
		unsupported(capture::camera_modes(None));
		unsupported(capture::open(&config));
	}
	if !cfg!(feature = "capture-screen") {
		unsupported(capture::displays());
		unsupported(capture::windows());
		unsupported(capture::apps());
		for source in [
			capture::Source::Display(Default::default()),
			capture::Source::Window("window".into()),
			capture::Source::App("app".into()),
		] {
			config.source = source;
			unsupported(capture::open(&config));
		}
	}
}

use super::*;

/// An unavailable render node must fail even on a machine with another usable driver.
#[test]
fn missing_driver_errors_instead_of_panicking() {
	// Also exercise automatic discovery wherever libva finds no decoder.
	if Decoder::new(VaapiConfig::new()).is_err() {
		assert!(Vaapi::open(&Codec::H264.into(), &Config::new()).is_err());
	}
	let config = Config {
		device: crate::Device::Render("/dev/dri/nonexistent".into()),
		..Config::new()
	};
	assert!(Vaapi::open(&Codec::H264.into(), &config).is_err());
}

/// A declared profile `kodecs-vaapi` can't decode, such as High 4:4:4 Predictive,
/// is refused before any driver is asked, on any host.
#[test]
fn an_unmapped_profile_is_refused() {
	let stream = Stream {
		h264_profile: Some(244),
		..Codec::H264.into()
	};
	match Vaapi::open(&stream, &Config::new()) {
		Err(Error::UnsupportedCodec(reason)) => assert!(reason.contains("244"), "{reason}"),
		Err(other) => panic!("expected a refusal, got {other:?}"),
		Ok(_) => panic!("opened a High 4:4:4 Predictive decoder"),
	}
}

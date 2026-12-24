use super::*;
use crate::Surface;

/// The engine test's picture decodes on a conforming decoder, and a decoder that takes it without
/// giving a picture back, as a Jetson's does where a container leaves the engines out, fails.
#[test]
fn only_a_decoder_that_gives_the_picture_back_answers() {
	let open = |name: &str| {
		let config = Config {
			backend: Choice::Named(name.to_owned()),
			..Config::new()
		};
		super::super::super::open(&Codec::H264.into(), &config).expect("open")
	};
	answers(open("kodecs-h264").as_mut()).expect("a software decoder answers");

	struct Mute;
	impl Backend for Mute {
		fn decode(&mut self, _access_unit: Bytes, _timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Picture>, Error> {
			Ok(None)
		}

		fn flush(&mut self) -> Result<(), Error> {
			Ok(())
		}

		fn name(&self) -> &str {
			"mute"
		}
	}
	assert!(answers(&mut Mute).is_err());
}

/// A host that is no Jetson refuses H.265 and AV1 as streams it cannot decode, so automatic
/// selection does not report a fault where NVDEC refused the stream too.
#[test]
fn a_host_without_a_node_refuses_the_stream() {
	if DECODER.node(None).is_some() {
		return;
	}
	for codec in [Codec::H265, Codec::Av1] {
		match super::super::open(&codec.into(), &Config::new()) {
			Ok(_) => eprintln!("skipping {codec:?}: this host decodes it"),
			Err(err) => assert!(matches!(err, Error::UnsupportedCodec(_)), "{codec:?}: {err:?}"),
		}
	}
}

/// A 4K keyframe past the megabyte a kernel driver's buffers hold decodes on a Jetson. Skips on a
/// host without a Jetson's codecs.
#[test]
fn a_jetson_decodes_a_4k_keyframe_over_a_megabyte() {
	use crate::encode::{self, Encoder};

	if !v4l2::jetson::present() {
		return;
	}
	let size = Size::new(3840, 2160);
	// Noise, which no encoder codes small.
	let mut seed = 1u32;
	let noise: Vec<u8> = std::iter::repeat_with(|| {
		seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
		(seed >> 24) as u8
	})
	.take(crate::I420::len(size).unwrap())
	.collect();
	let frame = Frame::new(
		Timestamp::from_micros(0).unwrap(),
		Surface::I420(crate::I420::new(size, noise).unwrap()),
	);
	let mut encoder = Encoder::new(&encode::Config {
		backend: encode::Backend::Named(NAME.into()),
		// An Orin NX takes a rate of 95 Mbit/s or more at 4K, then fails the first frame. At 80 the
		// noise codes to about 3.5 MB.
		bitrate: Some(moq_net::bandwidth::Rate::from_bps(80_000_000)),
		..encode::Config::new(size.width, size.height, crate::FrameRate::integer(30))
	})
	.expect("open the encoder");
	encoder.encode(&frame).expect("encode");
	encoder.flush().expect("flush");
	let unit = encoder.receive().expect("receive").expect("a keyframe");
	assert!(
		unit.payload.len() > super::super::CODED_SIZE as usize,
		"the keyframe is only {} bytes",
		unit.payload.len()
	);

	let config = Config {
		backend: Choice::Named(NAME.to_owned()),
		..Config::new()
	};
	let mut decoder = super::super::open(&Codec::H264.into(), &config).expect("open the decoder");
	decoder.decode(unit.payload, unit.timestamp, true).expect("decode");
	decoder.flush().expect("flush the decoder");
	let picture = decoder.receive().expect("receive").expect("a picture");
	assert_eq!(
		(picture.frame.surface.width(), picture.frame.surface.height()),
		(3840, 2160)
	);
}

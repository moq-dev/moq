use super::super::open;
use super::*;
use crate::device::v4l2::jetson::present;

fn config(width: u32, height: u32, framerate: u32) -> Config {
	Config::new(width, height, FrameRate::integer(framerate))
}

fn micros(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

/// An H.265 picture is recognized by its VCL NAL too, whose type sits a bit higher in the header.
#[test]
fn an_h265_picture_is_recognized_by_its_vcl_nal() {
	use super::super::has_picture;

	// A trailing picture and an IDR.
	assert!(has_picture(Codec::H265, &[0, 0, 0, 1, 1 << 1, 1]));
	assert!(has_picture(Codec::H265, &[0, 0, 1, 19 << 1, 1]));
	// VPS, SPS, PPS and SEI are not pictures.
	for kind in [32, 33, 34, 39] {
		assert!(!has_picture(Codec::H265, &[0, 0, 0, 1, kind << 1, 1]), "{kind}");
	}
}

/// On a Jetson, each codec's encoder gives back a stream its decoder turns into the
/// pictures that went in, opening on a keyframe that carries the parameter sets and keying
/// again where the caller cut. Skips on a host without a Jetson's codecs.
#[test]
fn a_jetson_round_trips_each_codec() {
	if !present() {
		return;
	}
	for codec in [Codec::H264, Codec::H265] {
		jetson_round_trip(codec);
	}
}

/// An encoder that takes a picture without coding it, as a Jetson's does where a container
/// leaves the engines out, does not pass for one that works.
#[test]
fn only_an_encoder_that_codes_the_picture_answers() {
	use super::super::super::{open, probe};

	let _exclusive = probe::exclusive();
	let config = Config {
		backend: Choice::Named(probe::NAME.to_owned()),
		..config(320, 240, 30)
	};
	let mut encoder = open(&config).expect("open the probe");
	answers(encoder.as_mut(), config.size()).expect("the probe answers");

	probe::lose_tail();
	let mut encoder = open(&config).expect("open the probe again");
	assert!(answers(encoder.as_mut(), config.size()).is_err());
}

/// Pictures the CPU writes into the encoder's reused buffers are the ones coded, with none of
/// the previous picture's bytes: the hardware reads through the CPU's caches. Skips on a host
/// without a Jetson's codecs.
#[test]
fn cpu_frames_reach_the_jetson_encoder() {
	use crate::decode::backend::{self as decode, Codec as DecodeCodec};

	if !present() {
		return;
	}
	let size = Size::new(320, 240);
	let config = Config {
		backend: Choice::Named(NAME.into()),
		..config(size.width, size.height, 30)
	};
	let mut encoder = open(&config).expect("open the encoder");
	let luma = |index: usize| [40u8, 200][index % 2];
	let mut units = Vec::new();
	for index in 0..40 {
		let mut data = vec![128u8; I420::len(size).unwrap()];
		data[..size.pixels() as usize].fill(luma(index));
		let picture = Surface::I420(I420::new(size, data).unwrap());
		encoder
			.encode(&Frame::new(micros(index as u64 * 33_333), picture), false)
			.expect("encode");
		units.extend(encoder.receive_all().expect("receive"));
	}
	units.extend(encoder.flush_all().expect("flush"));

	let config = crate::decode::Config {
		backend: crate::decode::Backend::Named(NAME.into()),
		..crate::decode::Config::new()
	};
	let mut decoder = decode::open(&DecodeCodec::H264.into(), &config).expect("open the decoder");
	let mut pictures = Vec::new();
	for unit in units {
		pictures.extend(
			decoder
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.expect("decode"),
		);
	}
	pictures.extend(decoder.flush_all().expect("decoder flush"));
	assert_eq!(pictures.len(), 40, "pictures went missing");
	for (index, picture) in pictures.iter().enumerate() {
		let i420 = picture.surface.to_i420().unwrap();
		let stale = i420.y().iter().filter(|&&y| y.abs_diff(luma(index)) > 40).count();
		assert_eq!(stale, 0, "picture {index} carries samples of the one before it");
	}
}

/// A flush that starts with a size change still pending gives back every picture: the old
/// size's end of sequence is not taken for the end of the stream, so the picture after the
/// change is not dropped. Skips on a host without a Jetson's codecs.
#[test]
fn a_jetson_flush_keeps_a_pending_size_change() {
	use crate::decode::backend::{self as decode, Codec as DecodeCodec};

	if !present() {
		return;
	}
	// The last size has one frame, so its source change is still pending when the flush
	// begins rather than handled by a later decode call.
	let sizes = [(Size::new(320, 240), 4u64), (Size::new(640, 480), 1)];
	let mut units = Vec::new();
	let mut index = 0u64;
	for (size, frames) in sizes {
		let config = Config {
			backend: Choice::Named(NAME.into()),
			..config(size.width, size.height, 30)
		};
		let mut encoder = open(&config).expect("open the encoder");
		let rgba = vec![128u8; size.width as usize * size.height as usize * 4];
		for frame in 0..frames {
			let picture = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
			encoder.encode(&picture, frame == 0).expect("encode");
			units.extend(encoder.receive_all().expect("receive"));
			index += 1;
		}
		units.extend(encoder.flush_all().expect("flush"));
	}
	assert_eq!(units.len() as u64, index, "access units went missing");

	let decode_config = crate::decode::Config {
		backend: crate::decode::Backend::Named(NAME.into()),
		..crate::decode::Config::new()
	};
	let mut decoder = decode::open(&DecodeCodec::H264.into(), &decode_config).expect("open the decoder");
	let mut pictures = Vec::new();
	for unit in units {
		pictures.extend(
			decoder
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.expect("decode"),
		);
	}
	pictures.extend(decoder.flush_all().expect("decoder flush"));
	let got: Vec<_> = pictures
		.iter()
		.map(|picture| (picture.surface.width(), picture.surface.height()))
		.collect();
	assert_eq!(got, [(320, 240), (320, 240), (320, 240), (320, 240), (640, 480)]);
}

/// With no backend named, a Jetson's encoder is the one chosen for every codec it encodes:
/// the NVIDIA backends ahead of it fail there and fall through to it.
#[test]
fn auto_chooses_the_jetson_encoder() {
	if !present() {
		return;
	}
	for codec in [Codec::H264, Codec::H265] {
		let config = Config {
			codec,
			backend: Choice::Auto,
			..config(320, 240, 30)
		};
		let encoder = super::super::super::open(&config).unwrap_or_else(|e| panic!("open {codec:?}: {e}"));
		assert_eq!(encoder.name(), NAME, "{codec:?}");
	}
}

fn jetson_round_trip(codec: Codec) {
	use crate::decode::backend::{self as decode, Codec as DecodeCodec};

	const FRAMES: u64 = 8;
	// A group boundary drains the encoder, after which it has to take frames again.
	const FLUSH: u64 = 3;
	const CUT: u64 = 5;

	let size = Size::new(320, 240);
	let config = Config {
		codec,
		backend: Choice::Named(NAME.into()),
		..config(size.width, size.height, 30)
	};
	let mut encoder = open(&config).unwrap_or_else(|e| panic!("open the {codec:?} encoder: {e}"));

	// A gradient in both axes, so a stride or chroma-order slip shows as a large error.
	let (w, h) = (size.width as usize, size.height as usize);
	let mut rgba = vec![255u8; w * h * 4];
	for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
		let (x, y) = (index % w, index / w);
		pixel[..3].copy_from_slice(&[
			(x * 255 / w) as u8,
			(y * 255 / h) as u8,
			((x + y) * 255 / (w + h)) as u8,
		]);
	}
	let expected = I420::from_rgba_inferred(&rgba, size).unwrap();

	let mut units = Vec::new();
	for index in 0..FRAMES {
		let frame = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
		let cut = index == 0 || index == CUT;
		encoder.encode(&frame, cut).expect("encode");
		units.extend(encoder.receive_all().expect("receive"));
		if index == FLUSH {
			units.extend(encoder.flush_all().expect("flush mid-stream"));
		}
	}
	units.extend(encoder.flush_all().expect("flush"));

	assert_eq!(units.len() as u64, FRAMES, "{codec:?}: access units went missing");
	assert!(units[0].keyframe, "{codec:?}: the stream does not open on a keyframe");
	let parameters = |annexb: &[u8]| {
		annexb.windows(4).any(|bytes| match (codec, bytes) {
			(Codec::H265, [0, 0, 1, header]) => (header >> 1) & 0x3f == 33,
			(_, [0, 0, 1, header]) => header & 0x1f == 7,
			_ => false,
		})
	};
	assert!(
		parameters(&units[0].payload),
		"{codec:?}: the first keyframe carries no SPS"
	);
	// The transfer curves of BT.601 and BT.709 are one curve under two code points.
	let declared = match codec {
		Codec::H264 => moq_mux::codec::h264::config(&units[0].payload),
		Codec::H265 => moq_mux::codec::h265::config(&units[0].payload),
		Codec::Av1 => unreachable!("V4L2 encodes no AV1"),
	};
	let color = declared.expect("parameter sets").color;
	let color = color.unwrap_or_else(|| panic!("{codec:?}: the SPS describes no colour"));
	assert_eq!(
		(color.primaries, color.matrix),
		(Some(6), Some(6)),
		"{codec:?}: {color:?}"
	);
	assert!(encoder.can_cut(), "{codec:?}: the encoder takes no keyframe request");
	assert!(units[CUT as usize].keyframe, "{codec:?}: the cut did not key");
	for (index, unit) in units.iter().enumerate() {
		assert_eq!(
			unit.timestamp,
			micros(index as u64 * 33_333),
			"{codec:?}: unit {index} out of order"
		);
		assert_eq!(
			unit.keyframe,
			keyframe_unit(codec, &unit.payload),
			"{codec:?}: unit {index}"
		);
	}

	let decode_config = crate::decode::Config {
		backend: crate::decode::Backend::Named(NAME.into()),
		..crate::decode::Config::new()
	};
	let target = match codec {
		Codec::H264 => DecodeCodec::H264,
		Codec::H265 => DecodeCodec::H265,
		Codec::Av1 => unreachable!("V4L2 encodes no AV1"),
	};
	let mut decoder = decode::open(&target.into(), &decode_config).expect("open the decoder");
	let mut pictures = Vec::new();
	for unit in units {
		pictures.extend(
			decoder
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.expect("decode"),
		);
	}
	pictures.extend(decoder.flush_all().expect("decoder flush"));
	assert_eq!(pictures.len() as u64, FRAMES, "{codec:?}: pictures went missing");

	// A lossy round trip of this smooth gradient lands within a few code values; a swapped
	// chroma plane or a stride bug misses by 30 or more.
	for (index, picture) in pictures.iter().enumerate() {
		let i420 = picture.surface.to_i420().unwrap();
		assert_eq!((i420.width(), i420.height()), (expected.width(), expected.height()));
		for (plane, (a, b)) in [
			(i420.y(), expected.y()),
			(i420.u(), expected.u()),
			(i420.v(), expected.v()),
		]
		.into_iter()
		.enumerate()
		{
			let error = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64;
			assert!(
				error < 8,
				"{codec:?}: picture {index} plane {plane} is off by {error} on average"
			);
		}
	}
}

/// On a Jetson, a transcode keeps its frames in NVMM from the decoder through the VIC's
/// scaling into the encoder, and the pictures that come out the far end are the ones that
/// went in. Skips on a host without a Jetson's codecs.
#[test]
fn a_jetson_transcodes_without_the_cpu() {
	use crate::Output;
	use crate::decode::backend::{self as decode, Codec as DecodeCodec};

	if !present() {
		return;
	}
	const FRAMES: u64 = 6;
	let (size, scaled) = (Size::new(320, 240), Size::new(160, 120));

	let (w, h) = (size.width as usize, size.height as usize);
	let mut rgba = vec![255u8; w * h * 4];
	for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
		let (x, y) = (index % w, index / w);
		pixel[..3].copy_from_slice(&[
			(x * 255 / w) as u8,
			(y * 255 / h) as u8,
			((x + y) * 255 / (w + h)) as u8,
		]);
	}
	let source = I420::from_rgba_inferred(&rgba, size).unwrap();

	let encoder = |size: Size| {
		open(&Config {
			codec: Codec::H264,
			backend: Choice::Named(NAME.into()),
			..config(size.width, size.height, 30)
		})
		.expect("open the encoder")
	};
	let decoder = |output: Output| {
		let config = crate::decode::Config {
			backend: crate::decode::Backend::Named(NAME.into()),
			output,
			..crate::decode::Config::new()
		};
		decode::open(&DecodeCodec::H264.into(), &config).expect("open the decoder")
	};
	let close = |picture: &I420, expected: &I420, what: &str| {
		assert_eq!(
			(picture.width(), picture.height()),
			(expected.width(), expected.height()),
			"{what}"
		);
		for (plane, (a, b)) in [
			(picture.y(), expected.y()),
			(picture.u(), expected.u()),
			(picture.v(), expected.v()),
		]
		.into_iter()
		.enumerate()
		{
			let error = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64;
			assert!(error < 8, "{what}: plane {plane} is off by {error} on average");
		}
	};

	// The source stream, from CPU frames.
	let mut first = encoder(size);
	let mut units = Vec::new();
	for index in 0..FRAMES {
		let frame = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
		first.encode(&frame, index == 0).expect("encode the source");
		units.extend(first.receive_all().expect("receive"));
	}
	units.extend(first.flush_all().expect("flush"));

	// Decoded into NVMM, scaled on the VIC, encoded from NVMM.
	let mut native = decoder(Output::Native);
	let mut second = encoder(scaled);
	let mut transcoded = Vec::new();
	let mut pictures = Vec::new();
	for unit in units {
		pictures.extend(
			native
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.expect("decode"),
		);
	}
	pictures.extend(native.flush_all().expect("decoder flush"));
	assert_eq!(pictures.len() as u64, FRAMES, "pictures went missing");
	for (index, picture) in pictures.into_iter().enumerate() {
		let Surface::DmaBuf(buffer) = &picture.surface else {
			panic!("picture {index} left NVMM for the CPU");
		};
		assert!(nvmm(buffer).is_some(), "picture {index} is not a Jetson surface");
		// What a consumer off the Jetson's engines imports.
		buffer.export().expect("export the NVMM DMA-BUF");
		// What a consumer without the Jetson's engines gets, read back through the mapping.
		close(
			&picture.surface.to_i420().unwrap(),
			&source,
			"a decoded picture read back",
		);

		let small = picture
			.resize(scaled, &crate::resize::Config::default())
			.expect("resize");
		let Surface::DmaBuf(buffer) = &small.surface else {
			panic!("picture {index} was scaled on the CPU");
		};
		assert!(nvmm(buffer).is_some(), "scaled picture {index} is not a Jetson surface");
		second.encode(&small, index == 0).expect("encode from NVMM");
		transcoded.extend(second.receive_all().expect("receive"));
	}
	transcoded.extend(second.flush_all().expect("flush"));
	assert_eq!(transcoded.len() as u64, FRAMES, "transcoded access units went missing");

	// The far end, read on the CPU, against the source scaled on the CPU.
	let expected = source.resize(scaled).unwrap();
	let mut cpu = decoder(Output::Cpu);
	let mut decoded = Vec::new();
	for unit in transcoded {
		decoded.extend(
			cpu.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.expect("decode the transcode"),
		);
	}
	decoded.extend(cpu.flush_all().expect("decoder flush"));
	assert_eq!(decoded.len() as u64, FRAMES, "transcoded pictures went missing");
	for picture in &decoded {
		let Surface::I420(i420) = &picture.surface else {
			panic!("Output::Cpu handed out a GPU surface");
		};
		close(i420, &expected, "a transcoded picture");
	}
}

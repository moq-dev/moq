use super::*;
#[cfg(feature = "openh264")]
use crate::encode::{Backend as EncodeBackend, Config as EncodeConfig, Encoder};

fn decode_config() -> Config {
	Config {
		device: crate::Device::Render(vaapi::test_node()),
		output: Output::Cpu,
		..Config::new()
	}
}

fn gpu_decode_config() -> Config {
	Config {
		output: Output::Native,
		..decode_config()
	}
}

#[cfg(feature = "openh264")]
/// A static RGBA gradient that varies in both axes, so the chroma planes have
/// spatial structure and a pitch or plane-split bug corrupts the picture.
fn gradient_rgba(width: u32, height: u32) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let mut buf = vec![0u8; w * h * 4];
	for y in 0..h {
		for x in 0..w {
			let i = (y * w + x) * 4;
			buf[i] = (x * 255 / w) as u8;
			buf[i + 1] = (y * 255 / h) as u8;
			buf[i + 2] = ((x + y) * 255 / (w + h)) as u8;
			buf[i + 3] = 255;
		}
	}
	buf
}

#[cfg(feature = "openh264")]
/// Mean absolute error between two equal-length planes.
fn mae(a: &[u8], b: &[u8]) -> u64 {
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64
}

#[cfg(feature = "openh264")]
/// H.264 through the real hardware: openh264 encodes a gradient (Annex-B with
/// inline SPS/PPS) and VA-API decodes it. Asserts the downloaded picture
/// matches the input, which a plane split or stride bug would shear, and that
/// the timestamp rides through with its picture.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn vaapi_h264_round_trip() {
	let (w, h) = (320u32, 240u32);
	let rgba = gradient_rgba(w, h);
	let expected = I420::from_rgba_inferred(&rgba, crate::Size::new(w, h)).unwrap();

	let mut encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut decoder = Vaapi::open(&Codec::H264.into(), &decode_config()).expect("VAAPI H.264 decoder");

	let mut decoded = Vec::new();
	for i in 0..10u64 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		let surface = Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
		let frame = Frame::new(Timestamp::from_micros(i * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			decoded.extend(decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap());
		}
	}

	assert!(!decoded.is_empty(), "VAAPI produced no frames");
	for (i, frame) in decoded.iter().enumerate() {
		// openh264 encodes IPPP, so the pictures come back in feed order.
		assert_eq!(
			frame.timestamp.as_micros().unwrap(),
			i as u128 * 33_333,
			"timestamp did not ride the picture"
		);
		let i420 = frame.surface.to_i420().unwrap();
		assert_eq!((i420.width(), i420.height()), (w, h));
		assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
		assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
		assert!(mae(i420.v(), expected.v()) < 8, "V plane corrupt");
	}
}

#[cfg(feature = "openh264")]
/// Native output hands out DMA-BUFs, and a CPU consumer of one gets the same
/// pixels it would have got by asking for CPU output.
///
/// The bargain the default rests on: native output does not take
/// `Surface::into_i420` away from whatever the frames are handed to. Byte-exact rather than approximate, because both sides are the same
/// hardware decoding the same units, and the read-back goes through the same
/// `vaDeriveImage` path the download does.
///
/// Needs no GPU beyond the VA-API device: this is about what a picture on the
/// GPU can still do for a consumer that is not on one.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn native_frames_still_answer_into_i420() {
	let (w, h) = (320u32, 240u32);
	let rgba = gradient_rgba(w, h);

	let mut encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut exporting = Vaapi::open(&Codec::H264.into(), &gpu_decode_config()).expect("VAAPI H.264 decoder");
	let mut downloading = Vaapi::open(&Codec::H264.into(), &decode_config()).expect("a second decoder");

	let mut exported = Vec::new();
	let mut downloaded = Vec::new();
	for i in 0..10u64 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		let surface = Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
		let frame = Frame::new(Timestamp::from_micros(i * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			let (payload, timestamp) = (encoded.payload, encoded.timestamp);
			exported.extend(exporting.decode_all(payload.clone(), timestamp, i == 0).unwrap());
			downloaded.extend(downloading.decode_all(payload, timestamp, i == 0).unwrap());
		}
	}
	assert!(!exported.is_empty(), "VAAPI produced no frames");
	assert_eq!(exported.len(), downloaded.len(), "the two decoders disagreed");

	for (i, (gpu, cpu)) in exported.iter().zip(&downloaded).enumerate() {
		let Surface::DmaBuf(buffer) = &gpu.surface else {
			panic!("frame {i} did not come back GPU-resident");
		};
		assert_eq!(buffer.format(), crate::DrmFormat::NV12);
		assert_eq!((buffer.width(), buffer.height()), (w, h));
		assert_eq!(gpu.timestamp, cpu.timestamp, "frame {i} lost its timestamp");

		let Surface::I420(reference) = &cpu.surface else {
			panic!("frame {i} came back GPU-resident under CPU output");
		};
		let read_back = gpu.surface.to_i420().expect("read the decoded surface back");
		assert_eq!(
			(read_back.width(), read_back.height()),
			(reference.width(), reference.height())
		);
		assert!(
			read_back.y() == reference.y(),
			"frame {i} read back a different Y plane"
		);
		assert!(
			read_back.u() == reference.u(),
			"frame {i} read back a different U plane"
		);
		assert!(
			read_back.v() == reference.v(),
			"frame {i} read back a different V plane"
		);
	}
}

/// Every H.264 profile that can carry 8-bit 4:2:0 opens on the node that decodes it. High 10
/// and High 4:2:2 do too, since a stream declaring one may still be 8-bit 4:2:0.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn declared_h264_profiles_open() {
	for profile_idc in [66, 77, 88, 100, 110, 122] {
		let stream = Stream {
			h264_profile: Some(profile_idc),
			..Codec::H264.into()
		};
		if let Err(err) = Vaapi::open(&stream, &decode_config()) {
			panic!("profile_idc {profile_idc}: {err}");
		}
	}
}

/// A driver whose exports the renderer cannot import costs no picture: the ones that found out
/// download like every later one.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn an_unimportable_export_is_downloaded() {
	let units = crate::decode::conformance::split(include_bytes!("../../test_data/bframes_64x64_pattern_30f.h264"));
	let mut decoder = Vaapi {
		decoder: Decoder::new(VaapiConfig {
			codec: kodecs_vaapi::Codec::H264,
			device: Some(vaapi::test_node()),
		})
		.unwrap(),
		export: Export::Trying,
		submitted: Submitted::new(Codec::H264),
		ready: VecDeque::new(),
		gpu: vaapi::context(&vaapi::test_node()).unwrap().session(gpu::Role::Decoder),
	};
	for unit in &units {
		if decoder.export == Export::Downloading {
			decoder
				.decode(unit.payload.clone(), unit.timestamp, unit.keyframe)
				.unwrap();
			continue;
		}
		let key = decoder.submitted.key(unit.timestamp).unwrap();
		decoder
			.submitted
			.remember(key, unit.timestamp, &unit.payload, unit.keyframe);
		let exported = decoder.decoder.decode_exported(&unit.payload, key).unwrap();
		if !exported.is_empty() {
			decoder.stop_exporting(exported).unwrap();
		}
	}
	assert_eq!(decoder.export, Export::Downloading);
	decoder.flush().unwrap();

	let mut timestamps = Vec::new();
	while let Some(frame) = decoder.ready.pop_front() {
		assert!(matches!(frame.surface, Surface::I420(_)));
		timestamps.push(frame.timestamp.as_micros().unwrap());
	}
	timestamps.sort_unstable();
	let expected: Vec<u128> = units.iter().map(|unit| unit.timestamp.as_micros().unwrap()).collect();
	assert_eq!(timestamps, expected, "a picture was dropped");
}

/// Regression: every picture fed in comes back out, which needs the flush.
///
/// A stream with B-frames keeps pictures in the DPB until later ones come
/// out ahead of them, so a stream simply stopping leaves its tail there. The
/// fixture is libx264 at High profile with three B-frames. The `decode` half
/// of the assertion is what keeps this honest, since a decoder that held
/// nothing back would pass the rest of it without a flush ever running.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn flushing_returns_the_tail_the_dpb_holds() {
	flushing_returns_the_tail(&decode_config());
}

/// The same for GPU-resident output, which drains through `flush_exported`
/// rather than `flush`. Without its own case it would be the one path where a
/// track's last pictures go missing, since the two drains are separate calls
/// into `kodecs-vaapi` and only one of them is on the default path.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn flushing_returns_the_tail_of_a_gpu_stream() {
	flushing_returns_the_tail(&gpu_decode_config());
}

/// Damaged H.264 leaves nothing a flush does not clear, downloaded or shared, so a corrupt
/// group costs no new VA-API session.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn a_flush_recovers_from_damaged_h264() {
	for config in [decode_config(), gpu_decode_config()] {
		let config = Config {
			backend: crate::decode::Backend::Named(NAME.into()),
			..config
		};
		assert!(crate::decode::conformance::check_h264_reset(&config) > 0);
	}
}

/// The same for H.265.
#[test]
#[ignore = "requires VA-API HEVC decode; run just rs gpu"]
fn a_flush_recovers_from_damaged_h265() {
	use crate::decode::conformance::{AccessUnit, check_reset};

	let units: Vec<_> = hevc_units(include_bytes!("../../test_data/main10_8bit.h265"))
		.into_iter()
		.enumerate()
		.map(|(index, (kind, payload))| AccessUnit {
			payload,
			timestamp: Timestamp::from_micros(index as u64 * 33_333).unwrap(),
			keyframe: (16..=23).contains(&kind),
		})
		.collect();
	let config = Config {
		backend: crate::decode::Backend::Named(NAME.into()),
		..decode_config()
	};
	assert!(check_reset(Codec::H265, &config, &units) > 0);
}

fn flushing_returns_the_tail(config: &Config) {
	let units = crate::decode::conformance::split(include_bytes!("../../test_data/bframes_64x64_pattern_30f.h264"));
	let mut decoder = Vaapi::open(&Codec::H264.into(), config).expect("VAAPI H.264 decoder");

	let mut streamed = Vec::new();
	for unit in &units {
		streamed.extend(
			decoder
				.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe)
				.unwrap(),
		);
	}
	assert!(
		streamed.len() < units.len(),
		"the DPB held nothing back, so this test proves nothing"
	);

	let flushed = decoder.flush_all().unwrap();
	// Timestamps have no total order across scales, so they compare as microseconds.
	let mut timestamps: Vec<u128> = streamed
		.iter()
		.chain(&flushed)
		.map(|frame| frame.timestamp.as_micros().unwrap())
		.collect();
	timestamps.sort_unstable();
	let expected: Vec<u128> = units.iter().map(|unit| unit.timestamp.as_micros().unwrap()).collect();
	assert_eq!(timestamps, expected, "the stream lost pictures at its end");

	// A second flush has nothing left to hand back, so the drain is idempotent
	// and a caller that flushes twice does not see a picture twice.
	assert!(decoder.flush_all().unwrap().is_empty());
}

#[cfg(feature = "openh264")]
/// A stream without B-frames comes out as it decodes, one picture per
/// access unit with nothing left for the flush.
///
/// openh264 declares one frame buffer, so a decoder that waits for the next
/// picture to need it hands each picture out one access unit late. A player
/// that keeps only the newest picture would show every one a frame interval
/// behind.
#[test]
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
fn a_stream_without_b_frames_is_not_held_back() {
	for config in [decode_config(), gpu_decode_config()] {
		let (w, h) = (320u32, 240u32);
		let rgba = gradient_rgba(w, h);
		let mut encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let mut decoder = Vaapi::open(&Codec::H264.into(), &config).expect("VAAPI H.264 decoder");

		for i in 0..5u64 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			let surface = Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
			let timestamp = Timestamp::from_micros(i * 33_333).unwrap();
			for encoded in encoder.encode_all(&Frame::new(timestamp, surface)).unwrap() {
				let decoded = decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap();
				let timestamps: Vec<Timestamp> = decoded.iter().map(|frame| frame.timestamp).collect();
				assert_eq!(timestamps, [timestamp], "picture {i} was held back");
			}
		}
		assert!(decoder.flush_all().unwrap().is_empty());
	}
}

// libx265, color=blue:s=128x128:r=30, info=0, one slice per picture.
// open_gop: 8 frames, keyint=4:bframes=3:b-adapt=0:open-gop=1:repeat-headers=1.
// Main 10: 2 frames, bframes=0, yuv420p10le or yuv420p. For the latter,
// copy the former's VPS and SPS profile_idc and compatibility flags (02 20
// instead of 01 60), leaving both SPS bit_depth_minus8 fields at zero.
fn hevc_units(data: &'static [u8]) -> Vec<(u8, Bytes)> {
	use moq_mux::codec::annexb;

	let mut data = Bytes::from_static(data);
	let mut iter = annexb::NalIterator::new(&mut data);
	let mut nals: Vec<_> = iter.by_ref().map(|nal| nal.unwrap()).collect();
	nals.extend(iter.flush().unwrap());

	let mut units = Vec::new();
	let mut current = Vec::new();
	for nal in nals {
		let kind = (nal[0] >> 1) & 0x3f;
		current.push(nal);
		// Each VCL NAL ends a picture, including any preceding parameter sets.
		if kind <= 31 {
			units.push((kind, annexb::build_prefix(&current)));
			current.clear();
		}
	}
	assert!(current.is_empty());
	units
}

fn decode_hevc(units: &[(u8, Bytes)]) -> Vec<Frame> {
	let mut decoder = Vaapi::open(&Codec::H265.into(), &decode_config()).expect("VA-API HEVC decoder");
	let mut frames = Vec::new();
	for (index, (kind, payload)) in units.iter().enumerate() {
		let timestamp = Timestamp::from_micros(index as u64).unwrap();
		frames.extend(
			decoder
				.decode_all(payload.clone(), timestamp, (16..=23).contains(kind))
				.unwrap(),
		);
	}
	frames.extend(decoder.flush_all().unwrap());
	frames
}

#[test]
#[ignore = "requires VA-API HEVC decode; run just rs gpu"]
fn open_gop_skips_rasl_only_when_joining_at_cra() {
	let units = hevc_units(include_bytes!("../../test_data/open_gop.h265"));
	assert_eq!(
		units.iter().map(|u| u.0).collect::<Vec<_>>(),
		[20, 21, 9, 8, 8, 1, 1, 0]
	);
	// Decode-order indices in display order. The three RASLs before CRA
	// need references from the preceding GOP, absent when joining there.
	let order = |frames: Vec<Frame>| {
		frames
			.iter()
			.map(|f| f.timestamp.as_micros().unwrap())
			.collect::<Vec<_>>()
	};
	assert_eq!(order(decode_hevc(&units)), [0, 3, 2, 4, 1, 7, 6, 5]);
	assert_eq!(order(decode_hevc(&units[1..])), [0, 6, 5, 4]);
}

#[test]
#[ignore = "requires VA-API HEVC decode; run just rs gpu"]
fn main10_with_eight_bit_samples_decodes() {
	let frames = decode_hevc(&hevc_units(include_bytes!("../../test_data/main10_8bit.h265")));
	assert_eq!(frames.len(), 2);
	for frame in frames {
		let pixels = frame.surface.to_i420().unwrap();
		assert_eq!((pixels.width(), pixels.height()), (128, 128));
		for (plane, blue) in [(pixels.y(), 41), (pixels.u(), 240), (pixels.v(), 110)] {
			assert!(plane.iter().all(|&sample| sample == blue));
		}
	}
}

#[test]
#[ignore = "requires VA-API HEVC decode; run just rs gpu"]
fn main10_with_ten_bit_samples_is_refused() {
	let units = hevc_units(include_bytes!("../../test_data/main10_10bit.h265"));
	let mut decoder = Vaapi::open(&Codec::H265.into(), &decode_config()).expect("VA-API HEVC decoder");
	assert!(decoder.decode(units[0].1.clone(), Timestamp::ZERO, true).is_err());
}

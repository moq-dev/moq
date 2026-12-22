use super::*;
use crate::{FrameRate, Output, Size, decode, encode};
use moq_net::Timestamp;

/// The rendition [`decoded_source`] encodes and decodes.
fn h264() -> hang::catalog::VideoConfig {
	hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x4d,
		constraints: 0,
		level: 40,
	})
}

/// `count` pictures of `pixels` encoded as H.264 and decoded again on `device`, so each is a
/// DMA-BUF there.
fn decoded_source(device: &crate::Device, pixels: &I420, count: usize) -> Vec<Frame> {
	let size = pixels.size();
	let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
	config.device = device.clone();
	config.backend = encode::Backend::Named(NAME.into());
	let mut source = encode::Encoder::new(&config).expect("hardware source encoder");
	assert_eq!(source.name(), NAME);
	let video = h264();
	let mut config = decode::Config::new();
	config.device = device.clone();
	config.backend = decode::Backend::Named(NAME.into());
	config.output = Output::Native;
	let mut decoder = decode::Decoder::new(&video, &config).expect("hardware source decoder");
	assert_eq!(decoder.name(), crate::decode::backend::vaapi::NAME);

	let mut frames = Vec::new();
	for index in 0..count {
		let timestamp = Timestamp::from_micros(index as u64 * 33_333).unwrap();
		let frame = Frame::new(timestamp, Surface::I420(pixels.clone()));
		for packet in source.encode_all(&frame).expect("encode source") {
			frames.extend(
				decoder
					.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
					.expect("decode source"),
			);
		}
	}
	for packet in source.flush_all().expect("finish source") {
		frames.extend(
			decoder
				.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
				.expect("decode source tail"),
		);
	}
	frames.extend(decoder.flush_all().expect("flush source decoder"));
	assert_eq!(frames.len(), count);
	assert!(
		frames.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
		"decode downloaded pixels"
	);
	frames
}

/// Decode one 1080p source and scale/encode every picture at each ladder size.
/// Explicitly requested hardware must fail, never skip or accept CPU transfers.
#[test]
#[ignore = "requires a VA-API decode/VPP/encode device; run just rs gpu"]
fn vaapi_1080p_ladder_stays_on_the_gpu() {
	const FRAMES: usize = 12;
	let device = crate::Device::Render(vaapi::test_node());
	let size = Size::new(1920, 1080);
	let pixels = I420::new(size, vec![128; size.pixels() as usize * 3 / 2]).unwrap();
	let video = h264();
	let frames = decoded_source(&device, &pixels, FRAMES);

	for size in [Size::new(1280, 720), Size::new(852, 480), Size::new(640, 360)] {
		let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
		config.device = device.clone();
		config.color = frames[0].surface.color();
		let mut encoder = Vaapi::new(&config).expect("rung encoder");
		let mut output = decode::Decoder::new(
			&video,
			&decode::Config {
				backend: decode::Backend::Named(NAME.into()),
				device: device.clone(),
				output: Output::Native,
				..decode::Config::new()
			},
		)
		.expect("rung decoder");
		assert_eq!(output.name(), crate::decode::backend::vaapi::NAME);
		let mut decoded = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			let scaled = frame
				.resize(
					size,
					&crate::resize::Config {
						device: device.clone(),
						output: Output::Native,
					},
				)
				.expect("VPP resize");
			assert!(
				matches!(scaled.surface, Surface::DmaBuf(_)),
				"{size}: resize downloaded pixels"
			);
			assert_eq!(scaled.size(), size);
			for packet in encoder.encode_all(&scaled, index == 0).expect("encode rung") {
				decoded.extend(
					output
						.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
						.expect("decode rung"),
				);
			}
		}
		decoded.extend(output.flush_all().expect("flush rung decoder"));
		assert_eq!(encoder.gpu_frames, FRAMES as u64, "{size}: encoder used CPU transfers");
		assert!(encoder.refused.is_empty());
		assert_eq!(decoded.len(), FRAMES, "{size}: lost output pictures");
		assert!(
			decoded.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
			"{size}: rung decoder downloaded pixels"
		);
		assert!(
			decoded.iter().all(|frame| frame.size() == size),
			"{size}: wrong output size"
		);
	}
}

/// Decodes AV1 temporal units with FFmpeg, an independent decoder, into `size` pictures.
fn ffmpeg_av1(units: &[Encoded], size: Size) -> Vec<I420> {
	use std::io::{Read, Write};
	use std::process::{Command, Stdio};

	let mut ffmpeg = Command::new("ffmpeg")
		.args(["-v", "error", "-f", "obu", "-i", "pipe:0"])
		.args([
			"-f",
			"rawvideo",
			"-pix_fmt",
			"yuv420p",
			"-fps_mode",
			"passthrough",
			"pipe:1",
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.expect("ffmpeg, from the dev shell");
	let mut input = ffmpeg.stdin.take().unwrap();
	let mut output = ffmpeg.stdout.take().unwrap();
	let mut raw = Vec::new();
	std::thread::scope(|scope| {
		scope.spawn(move || {
			for unit in units {
				input.write_all(&unit.payload).expect("feed ffmpeg");
			}
		});
		output.read_to_end(&mut raw).expect("read ffmpeg");
	});
	assert!(ffmpeg.wait().unwrap().success(), "ffmpeg refused the stream");
	let len = I420::len(size).unwrap();
	assert_eq!(raw.len() % len, 0, "a partial picture");
	raw.chunks_exact(len)
		.map(|picture| I420::new(size, picture.to_vec()).unwrap())
		.collect()
}

/// AV1 from DMA-BUFs (in place at whole superblocks, through the video processor otherwise)
/// and from CPU pixels: every keyframe, a forced cut included, carries the sequence header, and
/// a late joiner at the cut decodes the picture. A device that encodes no AV1 refuses it at open
/// under every selection instead.
#[test]
#[ignore = "requires a VA-API device and FFmpeg; run just rs gpu"]
fn av1_groups_decode_from_a_forced_cut() {
	const FRAMES: usize = 8;
	const CUT: usize = 4;
	let device = crate::Device::Render(vaapi::test_node());
	let config = |size: Size| {
		let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
		config.codec = Codec::Av1;
		config.device = device.clone();
		config.color = Some(Color::BT709);
		config.join = std::time::Duration::from_secs(10);
		config
	};

	let display = kodecs_vaapi::Display::open_drm_display(vaapi::test_node()).expect("open the test node");
	if let Err(reason) = kodecs_vaapi::encode::probe(&display, kodecs_vaapi::Codec::Av1) {
		eprintln!("no AV1 encoder, so it must refuse: {reason:#}");
		for backend in [
			encode::Backend::Auto,
			encode::Backend::Hardware,
			encode::Backend::Named(NAME.into()),
		] {
			let config = Config {
				backend,
				..config(Size::new(1280, 720))
			};
			let refused = encode::Encoder::new(&config).err().expect("no AV1 encoder here");
			assert!(matches!(refused, Error::NoEncoder(_)), "{refused:?}");
		}
		return;
	}

	// Varies in both axes in every plane, so a pitch, plane or padding bug corrupts it.
	let source = Size::new(1920, 1080);
	let plane = |w: usize, h: usize, seed: usize| {
		(0..w * h).map(move |i| (16 + (i % w * 100 / w) + (i / w * 100 / h) + seed) as u8)
	};
	let pixels = plane(1920, 1080, 0)
		.chain(plane(960, 540, 10))
		.chain(plane(960, 540, 24))
		.collect();
	let pixels = I420::new(source, pixels).unwrap().with_color(Color::BT709);
	let gpu = decoded_source(&device, &pixels, FRAMES);
	let cpu: Vec<Frame> = gpu
		.iter()
		.map(|frame| Frame::new(frame.timestamp, Surface::I420(pixels.clone())))
		.collect();

	for size in [Size::new(1280, 720), Size::new(640, 512)] {
		let expected = pixels.resize(size).unwrap();
		for (frames, imported) in [(&gpu, FRAMES as u64), (&cpu, 0)] {
			let mut encoder = Vaapi::new(&config(size)).expect("the AV1 encoder");
			let mut units = Vec::new();
			for (index, frame) in frames.iter().enumerate() {
				let resize = crate::resize::Config {
					device: device.clone(),
					output: Output::Native,
				};
				let scaled = frame.resize(size, &resize).expect("resize");
				units.extend(encoder.encode_all(&scaled, index == CUT).expect("encode"));
			}
			assert_eq!(units.len(), FRAMES, "{size}: a picture went missing");
			assert_eq!(encoder.gpu_frames, imported, "{size}: the wrong input path");
			for (index, unit) in units.iter().enumerate() {
				let keyframe = index % CUT == 0;
				assert_eq!(unit.keyframe, keyframe, "{size} picture {index}");
				let sequence = moq_mux::codec::av1::config(&unit.payload);
				assert_eq!(sequence.is_ok(), keyframe, "{size} picture {index}: sequence header");
				let Ok(sequence) = sequence else { continue };
				let hang::catalog::VideoCodec::AV1(av1) = &sequence.codec else {
					panic!("{size}: {}", sequence.codec);
				};
				assert_eq!((av1.profile, av1.bit_depth, av1.matrix_coefficients), (0, 8, 1));
				assert_eq!(
					(sequence.coded_width, sequence.coded_height),
					(Some(size.width), Some(size.height))
				);
			}

			let decoded = ffmpeg_av1(&units[CUT..], size);
			assert_eq!(decoded.len(), FRAMES - CUT, "{size}: a late joiner lost pictures");
			for picture in decoded {
				for (got, want) in [
					(picture.y(), expected.y()),
					(picture.u(), expected.u()),
					(picture.v(), expected.v()),
				] {
					let error = got
						.iter()
						.zip(want)
						.map(|(&a, &b)| u64::from(a.abs_diff(b)))
						.sum::<u64>();
					// The tolerance of the other two-generation round trips.
					assert!(error / (got.len() as u64) < 10, "{size}: a plane is off");
				}
			}
		}
	}

	// A size off the alignment is refused, unless the encoder may scale to one that fits.
	let display = kodecs_vaapi::Display::open_drm_display(vaapi::test_node()).unwrap();
	let limits = kodecs_vaapi::encode::probe(&display, kodecs_vaapi::Codec::Av1).unwrap();
	let odd = Size::new(1366, 762);
	let mut odd_config = config(odd);
	if limits.check(odd.width, odd.height).is_err() {
		assert!(Vaapi::new(&odd_config).is_err(), "{odd} went through unscaled");
	}
	odd_config.resize = Some(crate::resize::Config::default());
	let mut encoder = encode::Encoder::new(&odd_config).expect("scale to a size the driver codes");
	let size = encoder.size();
	assert_eq!(size, align(odd, limits.visible_alignment()));
	let mut units = Vec::new();
	for frame in &gpu {
		encoder.encode(frame).expect("encode");
		while let Some(unit) = encoder.receive().expect("receive") {
			units.push(unit);
		}
	}
	assert_eq!(ffmpeg_av1(&units, size).len(), FRAMES, "{size}: lost pictures");
	drop(encoder);

	// A standard-definition rendition of an HD source keeps the source's BT.709 through the probe.
	let small = Size::new(682, 380);
	let mut small_config = config(small);
	small_config.resize = Some(crate::resize::Config::default());
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let rendition = runtime
		.block_on(small_config.probe())
		.expect("probe a size the encoder scales to");
	let coded = align(small, limits.visible_alignment());
	assert_eq!(
		(rendition.coded_width, rendition.coded_height),
		(Some(coded.width), Some(coded.height))
	);
}

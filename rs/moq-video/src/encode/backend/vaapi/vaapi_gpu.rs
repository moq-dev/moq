use super::*;
use crate::{FrameRate, Output, Size, decode, encode};
use moq_net::Timestamp;

/// Decode one 1080p source and scale/encode every picture at each ladder size.
/// Explicitly requested hardware must fail, never skip or accept CPU transfers.
#[test]
#[ignore = "requires a VA-API decode/VPP/encode device; run just rs gpu"]
fn vaapi_1080p_ladder_stays_on_the_gpu() {
	const FRAMES: usize = 12;
	let size = Size::new(1920, 1080);
	let mut config = Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
	let device = crate::Device::Render(vaapi::test_node());
	config.device = device.clone();
	config.backend = encode::Backend::Named(NAME.into());
	let mut source = encode::Encoder::new(&config).expect("hardware source encoder");
	assert_eq!(source.name(), NAME);
	let video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x4d,
		constraints: 0,
		level: 40,
	});
	let mut config = decode::Config::new();
	config.device = device.clone();
	config.backend = decode::Backend::Named(NAME.into());
	config.output = Output::Native;
	let mut decoder = decode::Decoder::new(&video, &config).expect("hardware source decoder");
	assert_eq!(decoder.name(), crate::decode::backend::vaapi::NAME);

	let pixels = I420::new(size, vec![128; size.pixels() as usize * 3 / 2]).unwrap();
	let mut frames = Vec::new();
	for index in 0..FRAMES {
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
	assert_eq!(frames.len(), FRAMES);
	assert!(
		frames.iter().all(|frame| matches!(frame.surface, Surface::DmaBuf(_))),
		"decode downloaded pixels"
	);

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

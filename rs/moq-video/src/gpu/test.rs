use super::*;

/// The Vulkan identity of the GPU here whose UUID is `wanted`.
#[cfg(any(feature = "nvidia", feature = "vaapi"))]
pub(super) fn device(wanted: impl Fn([u8; 16]) -> bool) -> crate::frame::vulkan::Device {
	let instance = vulkan::Instance::open().expect("Vulkan");
	let found = std::cell::RefCell::new(None);
	instance
		.find(|id| {
			let matches = wanted(id.device_uuid);
			if matches {
				*found.borrow_mut() = Some(crate::frame::vulkan::Device {
					device_uuid: id.device_uuid,
					driver_uuid: id.driver_uuid,
					render_node: None,
				});
			}
			matches
		})
		.expect("enumerate");
	found.into_inner().expect("no Vulkan driver exposes the GPU under test")
}

/// Encode `count` pictures of noise, which keeps a video engine busy, and decode them back.
#[cfg(any(feature = "nvidia", feature = "vaapi"))]
pub(super) fn work(encoder: &mut crate::encode::Encoder, decoder: &mut crate::decode::Decoder, count: u64) {
	use crate::{Frame, I420, Surface};

	let size = crate::Size::new(1920, 1080);
	let mut seed = 0x9e37_79b9_u32;
	let pixels = (0..size.pixels() as usize * 3 / 2)
		.map(|_| {
			seed ^= seed << 13;
			seed ^= seed >> 17;
			seed ^= seed << 5;
			seed as u8
		})
		.collect();
	let pixels = I420::new(size, pixels).unwrap();
	for index in 0..count {
		let timestamp = moq_net::Timestamp::from_micros(index * 33_333).unwrap();
		let frame = Frame::new(timestamp, Surface::I420(pixels.clone()));
		for packet in encoder.encode_all(&frame).expect("encode") {
			decoder
				.decode_all(&packet.payload, packet.timestamp, packet.keyframe)
				.expect("decode");
		}
	}
}

/// A 1080p H.264 encoder and decoder of the backends called `names`, on `device`.
#[cfg(any(feature = "nvidia", feature = "vaapi"))]
pub(super) fn codecs(names: [&str; 2], device: crate::Device) -> (crate::encode::Encoder, crate::decode::Decoder) {
	let mut encode = crate::encode::Config::new(1920, 1080, crate::FrameRate::new(30, 1).unwrap());
	encode.device = device.clone();
	encode.backend = crate::encode::Backend::Named(names[0].into());
	let mut decode = crate::decode::Config::new();
	decode.device = device;
	decode.backend = crate::decode::Backend::Named(names[1].into());
	let video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x4d,
		constraints: 0,
		level: 40,
	});
	(
		crate::encode::Encoder::new(&encode).expect("encoder"),
		crate::decode::Decoder::new(&video, &decode).expect("decoder"),
	)
}

/// The caller's `render_node` never matters to a device no driver exposes.
#[test]
fn an_unknown_device_is_an_error() {
	let device = crate::frame::vulkan::Device {
		device_uuid: *b"no such device!!",
		driver_uuid: [0; 16],
		render_node: None,
	};
	assert!(Monitor::new(&device).is_err());
}

/// Codecs on it record under its render node, and i915 sends nothing once it is rebound.
#[test]
fn work_after_a_wedge_shows_the_device_recovered() {
	let node = Identity::RenderNode(u64::MAX);
	let records = [Identity::Uuid(*b"wedged-then-work"), node].map(Watch::new);
	let lost = || records.iter().any(|watch| watch.record.read().is_lost());
	announce(
		&records,
		uevent::Event {
			sequence: 1,
			kind: uevent::Kind::Wedged,
		},
	);
	assert!(lost());
	record::Context::open(node).worked();
	assert!(!lost());
}

/// A caller polls it from a task that may move between threads.
#[test]
fn a_monitor_moves_between_threads() {
	fn check<T: Send + Sync>() {}
	check::<Monitor>();
}

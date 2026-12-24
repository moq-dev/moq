use super::test::{codecs, device, work};
use super::*;

#[test]
#[ignore = "requires a Linux NVIDIA GPU with NVENC, NVDEC, and Vulkan; run just rs nvidia"]
fn nvenc_and_nvdec_sessions_move_the_snapshot() {
	// The device both codecs open below: Vulkan may list the GPUs in another order.
	let cuda = kodecs_nvenc::cuda::open(0).expect("CUDA");
	let opened = crate::frame::cuda::uuid(cuda.cu_device()).unwrap();
	let mut monitor = Monitor::new(&device(|uuid| uuid == opened)).unwrap();
	let idle = monitor.snapshot();
	eprintln!("idle {idle:#?}");
	assert!(idle.device.model.contains("NVIDIA"));
	assert_eq!(idle.device.health, Health::Usable);
	assert_eq!((idle.process.encoders, idle.process.decoders), (0, 0));
	assert!(idle.process.memory_available.expect("VK_EXT_memory_budget") > 0);
	assert!(idle.device.encoders.is_some());

	let (mut encoder, mut decoder) = codecs(["nvenc", "nvdec"], crate::Device::Auto);
	work(&mut encoder, &mut decoder, 90);
	let busy = monitor.snapshot();
	eprintln!("busy {busy:#?}");
	assert_eq!((busy.process.encoders, busy.process.decoders), (1, 1));
	// Other processes share the device, so only this one's session is certain.
	assert!(busy.device.encoders.unwrap() >= 1);
	assert!(busy.device.memory.unwrap().used > 0);
	assert!(busy.device.utilization.encoder.is_some() && busy.device.utilization.decoder.is_some());
	assert_eq!(busy.device.health, Health::Usable);

	drop((encoder, decoder));
	let closed = monitor.snapshot();
	assert_eq!((closed.process.encoders, closed.process.decoders), (0, 0));
}

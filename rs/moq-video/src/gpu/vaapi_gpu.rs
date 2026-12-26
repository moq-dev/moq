use std::os::unix::fs::MetadataExt;

use super::test::{codecs, device, work};
use super::*;

/// VA-API names a GPU by its render node and the monitor by its UUID, so this also shows the
/// two meet.
#[test]
#[ignore = "requires a VA-API and Vulkan device; run just rs gpu"]
fn vaapi_sessions_move_the_snapshot() {
	let path = crate::frame::vaapi::test_node();
	let node = std::fs::metadata(&path).unwrap().rdev();
	let gpu = device(|uuid| vulkan::Physical::open(uuid).is_ok_and(|physical| physical.render_node == Some(node)));
	let mut monitor = Monitor::new(&gpu).unwrap();
	let idle = monitor.snapshot();
	eprintln!("idle {idle:#?}");
	assert!(!idle.device.model.is_empty());
	assert_eq!(idle.device.health, Health::Usable);
	assert_eq!((idle.process.encoders, idle.process.decoders), (0, 0));
	let available = idle.process.memory_available.expect("VK_EXT_memory_budget");
	assert!(available > 0);

	let (mut encoder, mut decoder) = codecs(["vaapi", "vaapi"], crate::Device::Render(path.clone()));
	work(&mut encoder, &mut decoder, 90);
	let busy = monitor.snapshot();
	eprintln!("busy {busy:#?}");
	assert_eq!((busy.process.encoders, busy.process.decoders), (1, 1));
	assert_eq!(busy.device.health, Health::Usable);
	// Absent where the driver has no counter, or none this process may read.
	if let Some(encoder) = busy.device.utilization.encoder {
		assert!(encoder > 0.0, "ninety 1080p frames left the engine idle");
	}
	match &monitor.driver {
		Driver::Amdgpu(_) => {
			let (before, after) = (idle.device.memory.unwrap(), busy.device.memory.unwrap());
			assert_eq!(before.total, after.total);
			assert!(after.used > 0);
		}
		_ => assert_eq!(busy.device.memory, None),
	}

	drop((encoder, decoder));
	let closed = monitor.snapshot();
	assert_eq!((closed.process.encoders, closed.process.decoders), (0, 0));

	// Vulkan Video needs RADV.
	#[cfg(feature = "vulkan-video")]
	if matches!(monitor.driver, Driver::Amdgpu(_)) {
		crate::encode::backend::vulkan::lose(gpu);
		assert_eq!(monitor.snapshot().device.health, Health::Lost);
		let (mut encoder, mut decoder) = codecs(["vaapi", "vaapi"], crate::Device::Render(path));
		work(&mut encoder, &mut decoder, 1);
		assert_eq!(monitor.snapshot().device.health, Health::Reset);
	}
}

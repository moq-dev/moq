use super::*;

fn heap(flags: vk::MemoryHeapFlags) -> vk::MemoryHeap {
	vk::MemoryHeap { size: 0, flags }
}

fn budget(heaps: &[(u64, u64)]) -> vk::PhysicalDeviceMemoryBudgetPropertiesEXT<'static> {
	let mut properties = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
	for (i, (budget, usage)) in heaps.iter().enumerate() {
		properties.heap_budget[i] = *budget;
		properties.heap_usage[i] = *usage;
	}
	properties
}

#[test]
fn headroom_is_the_roomiest_device_heap_and_never_system_memory() {
	let heaps = [
		heap(vk::MemoryHeapFlags::empty()),
		heap(vk::MemoryHeapFlags::DEVICE_LOCAL),
		heap(vk::MemoryHeapFlags::DEVICE_LOCAL),
	];
	assert_eq!(
		headroom(&heaps, &budget(&[(1 << 40, 0), (8_000, 3_000), (256, 16)])),
		Some(5_000)
	);
}

#[test]
fn usage_past_the_budget_leaves_none() {
	let heaps = [heap(vk::MemoryHeapFlags::DEVICE_LOCAL)];
	assert_eq!(headroom(&heaps, &budget(&[(100, 150)])), Some(0));
	assert_eq!(headroom(&[], &budget(&[])), None);
}

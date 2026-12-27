use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
	pub(crate) static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
	/// Bytes this thread allocated, less those it freed
	pub(crate) static HEAP: Cell<isize> = const { Cell::new(0) };
}
struct Count;
#[global_allocator]
static ALLOCATOR: Count = Count;

// SAFETY: All pointers and layouts pass unchanged to the system allocator.
unsafe impl GlobalAlloc for Count {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		ALLOCATIONS.set(ALLOCATIONS.get().wrapping_add(1));
		HEAP.set(HEAP.get().wrapping_add_unsigned(layout.size()));
		// SAFETY: The caller supplied a valid layout.
		unsafe { System.alloc(layout) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		HEAP.set(HEAP.get().wrapping_sub_unsigned(layout.size()));
		// SAFETY: The allocation came from System with this layout.
		unsafe { System.dealloc(ptr, layout) }
	}
}

/// Count the scheduler as well as the frame. A newly opened group's first datagram
/// creates its queue indexes. A drained group reuses them on subsequent sends.
#[test]
fn datagram_queue_allocations() {
	use super::*;
	let mut pair = Pair::default();
	let (client, server) = pair.connect();
	let group = pair.client_conn_mut(client).send_groups().open(0);
	let payload = Bytes::from(vec![7; 1024]);
	let header = [1; 24];
	let mut counts = [0; 2];
	for count in &mut counts {
		let mut body = header.as_slice().chain(payload.clone());
		let web = Bytes::from_static(&[2; 8]).chain(&mut body as &mut dyn Buf);
		let options = send::Options {
			group: Some(&group),
			priority: 0,
		};
		let before = ALLOCATIONS.get();
		pair.client_datagrams(client).send(web, options).unwrap();
		*count = ALLOCATIONS.get() - before;
		assert!(!body.has_remaining());
		pair.drive();
		let received = pair.server_datagrams(server).recv().unwrap();
		assert_eq!(&received[..8], &[2; 8]);
		assert_eq!(&received[8..32], &header);
		assert_eq!(received[32..], payload);
	}
	eprintln!("datagram queue allocations (first, drained): {counts:?}");
	assert_eq!(counts[1], 0);
}

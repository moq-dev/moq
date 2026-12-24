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

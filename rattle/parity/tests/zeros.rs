//! That a new slab is all zeros, though the allocator's memory is dirty. Rattle's proof takes that from `alloc_zeroed`.

use parity::StreamSlab;
use std::alloc::{GlobalAlloc, Layout, System};

/// Rust's allocator, but what it doesn't promise to be zeros isn't.
struct Dirty;

// SAFETY: `System` does all but the writes, which stay in the block that it gave.
unsafe impl GlobalAlloc for Dirty {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		// SAFETY: the caller's, and a block has all of its layout's bytes.
		unsafe {
			let block = System.alloc(layout);
			if !block.is_null() {
				block.write_bytes(0xaa, layout.size());
			}
			block
		}
	}

	unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
		// SAFETY: the caller's.
		unsafe { System.dealloc(block, layout) }
	}

	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		// SAFETY: the caller's.
		unsafe { System.alloc_zeroed(layout) }
	}
}

#[global_allocator]
static HEAP: Dirty = Dirty;

/// The first slab, and then one that takes the place of a slab that was written to and freed.
#[test]
fn a_new_slab_is_zeros() {
	for size in [1, 8, 256, 4096, 1 << 18] {
		let mut store = StreamSlab::new(size, 2);
		for round in 0..3 {
			let tail = store.tail(1).expect("a slab");
			assert_eq!(tail.len(), size as usize);
			assert_eq!(tail.iter().position(|it| *it != 0), None, "{size} {round}");
			tail.fill(0x55);
			store.trim();
			assert_eq!(store.allocated(), 0);
		}
	}
}

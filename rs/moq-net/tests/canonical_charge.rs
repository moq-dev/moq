//! What a canonical frame's storage really costs, measured against its bill.
//!
//! A relay keeps one canonical copy of each frame it received and bills it once. A frame
//! streamed in chunks copies into storage of its own, which must be billed like a whole one.
//! A counting allocator needs the whole binary to itself, hence a test of its own.

#![cfg(target_pointer_width = "64")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use moq_net::fuzz::CanonicalStorage;

thread_local! {
	/// Bytes this thread has allocated and not yet freed, so concurrent tests don't mix.
	static LIVE: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// Accounting only. Every call forwards to the system allocator unchanged.
// SAFETY: every operation forwards the caller's layout and pointer to System unchanged.
unsafe impl GlobalAlloc for Counting {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		let _ = LIVE.try_with(|live| live.set(live.get() + layout.size()));
		// SAFETY: the system allocator receives the caller-provided layout unchanged.
		unsafe { System.alloc(layout) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(layout.size())));
		// SAFETY: the pointer and layout came from this allocator unchanged.
		unsafe { System.dealloc(ptr, layout) }
	}
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const FRAMES: usize = 1024;

/// Heap held and bytes billed per frame by a fixture, net of the fixture's own frame list,
/// checking that dropping it frees it all.
fn measure(build: impl FnOnce() -> CanonicalStorage) -> (usize, u64) {
	let before = LIVE.with(Cell::get);
	let storage = build();
	let heap = LIVE.with(Cell::get) - before;
	// The fixture's own list of owners is not cache storage.
	let owners = FRAMES * size_of::<usize>();
	let charged = storage.size();
	drop(storage);
	assert_eq!(LIVE.with(Cell::get), before, "dropping the storage releases all of it");
	((heap - owners) / FRAMES, charged / FRAMES as u64)
}

/// A frame's bill matches its heap whether it was streamed in chunks or handed over
/// whole.
#[test]
fn chunked_canonical_charge_tracks_real_memory() {
	// One-time setup, including lock-order classes for each fixture, stays out of the measurement.
	drop(CanonicalStorage::new(FRAMES, 1));
	drop(CanonicalStorage::chunked(FRAMES));
	let (whole_heap, whole_charged) = measure(|| CanonicalStorage::new(FRAMES, 1));
	let (heap, charged) = measure(|| CanonicalStorage::chunked(FRAMES));
	eprintln!(
		"whole: charged {whole_charged} B/frame against {whole_heap} B; chunked: charged {charged} B/frame against {heap} B"
	);
	// Within a few bytes: the fixture's own bookkeeping, spread over every frame.
	for (heap, charged) in [(whole_heap, whole_charged), (heap, charged)] {
		assert!(
			heap.abs_diff(charged as usize) <= 4,
			"charged {charged} B/frame against {heap} B of real heap"
		);
	}
}

/// Per-group allocations must not disappear into the per-frame average.
#[test]
fn attached_group_charge_tracks_real_memory() {
	let live = || LIVE.with(Cell::get);
	CanonicalStorage::group_heap(live);
	let before = live();
	let (heap, billed) = CanonicalStorage::group_heap(live);
	assert_eq!(live(), before, "dropping the group releases all of it");
	assert_eq!(heap as u64, billed);
}

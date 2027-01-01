//! What a cached group really costs, measured against what the pool charges for it.
//!
//! `cache::ENTRY_OVERHEAD` is derived from `size_of`, which keeps it following the
//! structs but proves nothing about the heap the structs actually take. This weighs
//! the process: cache groups with small frames
//! and compare the bytes the allocator handed out against the bytes the pool believes
//! it is holding. A relay is killed when those two diverge.
//!
//! A counting allocator needs the whole binary to itself, hence a test of its own.

// Every size here is pointer-width dependent, and the derivation is checked on the
// 64-bit targets a relay runs on.
#![cfg(target_pointer_width = "64")]
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use moq_net::frame::Frame;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use moq_net::{Timestamp, broadcast, cache, track};

thread_local! {
	/// Bytes *this* thread has allocated and not yet freed. Per-thread and not a
	/// global counter because the harness may run tests concurrently in one process,
	/// which would fold another test's allocations into the measurement.
	///
	/// `const` initialised, so reading it from inside the allocator cannot allocate
	/// and recurse.
	static LIVE: Cell<usize> = const { Cell::new(0) };
}

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

struct Counting;

// Accounting only. Every call forwards to the system allocator unchanged.
// SAFETY: this allocator delegates every operation to System and only updates a thread-local counter.
unsafe impl GlobalAlloc for Counting {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		// `try_with`, because TLS is unavailable while a thread is being torn down.
		let _ = LIVE.try_with(|live| live.set(live.get() + layout.size()));
		// SAFETY: the layout came from the caller and is passed unchanged to System.
		unsafe { System.alloc(layout) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		let _ = LIVE.try_with(|live| live.set(live.get().saturating_sub(layout.size())));
		// SAFETY: the pointer and layout were returned by this allocator unchanged.
		unsafe { System.dealloc(ptr, layout) }
	}
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Payload bytes per frame in the chat shape, where bookkeeping is most of the cost.
const PAYLOAD: usize = 150;

/// Enough groups that the track's containers reach their amortised per-entry cost
/// and the one-off setup washes out.
const GROUPS: usize = 4096;

/// Cache `GROUPS` groups of the supplied shape and compare their heap against
/// what the pool charged, both in bytes per group.
fn measure(frames: usize, payload: usize) -> (usize, u64) {
	// Unbounded: nothing may be evicted underneath the measurement.
	let pool = cache::Pool::unbounded();
	let mut info = broadcast::Info::new();
	info.pool = pool.clone();

	let broadcast = info.produce();
	let track = broadcast.create_track("chat", timed()).unwrap();

	// Warm up outside the measurement so the track's own one-time allocations and
	// any lazy statics aren't billed to the groups.
	let group = track
		.append_group(Frame::new(Timestamp::ZERO, vec![0u8; payload]))
		.unwrap();
	group.finish().unwrap();

	let before_heap = LIVE.with(Cell::get);
	let before_charge = pool.used();

	for key in 1..=GROUPS as u64 {
		let timestamp = Timestamp::from_millis(key).unwrap();
		let mut group = track.append_group(Frame::new(timestamp, vec![0u8; payload])).unwrap();
		for _ in 1..frames {
			group.write_frame(Frame::new(timestamp, vec![0u8; payload])).unwrap();
		}
		group.finish().unwrap();
	}

	let heap = (LIVE.with(Cell::get) - before_heap) / GROUPS;
	let charged = (pool.used() - before_charge) / GROUPS as u64;

	// Keep the cache alive until both numbers are read.
	drop(track);
	drop(broadcast);

	(heap, charged)
}

/// The charge has to be the same order as the memory, or `MOQ_CACHE_CAPACITY` is a
/// number about something else. Undercharging is the fatal direction: the pool evicts
/// nothing until it thinks it is full, and the process dies first.
#[test]
fn charge_tracks_real_memory() {
	let (heap, charged) = measure(1, PAYLOAD);

	assert!(
		charged as usize >= heap / 2,
		"charged {charged} B/group against {heap} B of real heap: the pool is undercounting"
	);
	assert!(
		charged as usize <= heap * 2,
		"charged {charged} B/group against {heap} B of real heap: the pool is overcounting"
	);
}

#[test]
fn many_small_frames_charge_tracks_real_memory() {
	let (heap, charged) = measure(64, 1);
	eprintln!("64 one-byte frames: charged {charged} B/group against {heap} B of real heap");
	assert!(
		charged as usize >= heap / 2,
		"charged {charged} B/group against {heap} B of real heap"
	);
	assert!(
		charged as usize <= heap * 2,
		"charged {charged} B/group against {heap} B of real heap"
	);
}

/// An ordered reader waiting below a missing group holds no more than its cache does, however many
/// groups land above it.
#[test]
fn a_reader_waiting_at_a_gap_stays_bounded() {
	const WARM: u64 = 1024;
	const CAPACITY: u64 = 64 * 1024;

	let mut info = broadcast::Info::new();
	info.pool = cache::Pool::new(cache::Config::default().with_capacity(CAPACITY));
	let broadcast = info.produce();
	let track = broadcast.create_track("chat", timed().with_max_age(None)).unwrap();
	// Held, so the publisher may still create the group missing below.
	let requests = track.requests();
	let mut range = track::Range::default();
	range.start = track::Start::Oldest;
	// Up to the missing group, so the reader asks for nothing the cache lets go above it.
	range.end = Some(1);
	let mut reader = track
		.subscribe(track::Subscription::default().with_ranges([range]))
		.ordered();
	let waiter = kio::Waiter::noop();

	let mut feed = |keys: std::ops::Range<u64>| {
		let mut handed = 0;
		for key in keys {
			let timestamp = Timestamp::from_millis(key).unwrap();
			let group = requests
				.create_group(Frame::new(timestamp, vec![0u8; PAYLOAD]))
				.unwrap();
			group.finish().unwrap();
			while let std::task::Poll::Ready(item) = reader.poll_next_item(&waiter) {
				assert!(item.unwrap().is_some(), "the track is open");
				handed += 1;
			}
		}
		(LIVE.with(Cell::get), handed)
	};
	assert_eq!(feed(0..1).1, 1);
	// Far past the cache's capacity before measuring, so everything it bounds is at its size.
	let (warm, early) = feed(2..WARM);
	let (later, late) = feed(WARM..5 * WARM);
	assert_eq!((early, late), (0, 0), "the reader waits below group 1");
	let grown = later.saturating_sub(warm);
	assert!(grown < CAPACITY as usize / 4, "grew {grown} B over {} groups", 4 * WARM);
}

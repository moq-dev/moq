//! The worker's UDP send and pump path must not allocate in steady state.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(uring)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::UdpSocket;

use moq_uring::{Config, Error, Worker, udp};

/// Counts the heap operations of a thread while it is counting, so a test can
/// bracket one call without other threads (the harness, helpers) adding to it.
struct CountingAlloc;

thread_local! {
	// Const-initialized and without a destructor, so reading them from the
	// allocator never allocates and works for the whole life of the thread.
	static ENABLED: Cell<bool> = const { Cell::new(false) };
	static ALLOCS: Cell<usize> = const { Cell::new(0) };
	static DEALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every operation forwards the caller's layout and pointer to System unchanged.
unsafe impl GlobalAlloc for CountingAlloc {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		if ENABLED.get() {
			ALLOCS.set(ALLOCS.get() + 1);
		}
		// SAFETY: forwarded unchanged to the system allocator.
		unsafe { System.alloc(layout) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		if ENABLED.get() {
			DEALLOCS.set(DEALLOCS.get() + 1);
		}
		// SAFETY: `ptr` and `layout` came from the system allocator.
		unsafe { System.dealloc(ptr, layout) }
	}
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// Start counting this thread's heap operations.
fn count_from_zero() {
	ALLOCS.set(0);
	DEALLOCS.set(0);
	ENABLED.set(true);
}

/// Stop counting, returning this thread's (allocations, deallocations) since the start.
fn counted() -> (usize, usize) {
	ENABLED.set(false);
	(ALLOCS.get(), DEALLOCS.get())
}

const SENDS: usize = 1_000;

#[test]
fn steady_state_sends_do_not_allocate() {
	let mut worker = match Worker::new(Config::default()) {
		Ok(worker) => worker,
		Err(Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring allocation test: {reason}");
			return;
		}
		Err(err) => panic!("worker setup failed: {err}"),
	};
	let handle = worker.handle();
	// One transmit buffer without GSO, so every send stages four datagrams and
	// the next acquire waits on their completions.
	let mut config = udp::Config::default();
	config.gso = false;
	config.tx_buffers_max = 1;
	let socket = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), config)
		.expect("socket");
	let sink = UdpSocket::bind("127.0.0.1:0").expect("bind sink");
	let to = sink.local_addr().expect("sink address");

	// The worker polls this future on this thread, so the per-thread count
	// sees every allocation the send path makes.
	let (acquires, stage_allocs, stage_deallocs) = worker
		.block_on(async {
			// Grow every reusable pool before observing the steady state.
			for _ in 0..100 {
				let mut tx = socket.acquire().await.expect("warmup acquire");
				tx.resize(4800, 0x5a);
				tx.send(udp::Transmit::new(to, 1200)).expect("warmup send");
			}

			let mut acquires = 0;
			let mut stage_allocs = 0;
			let mut stage_deallocs = 0;
			for _ in 0..SENDS {
				// A pending acquire allocates one kio waiter identity; pumping
				// the previous send's completions must add nothing on top.
				count_from_zero();
				let mut tx = socket.acquire().await.expect("acquire");
				acquires += counted().0;

				count_from_zero();
				tx.resize(4800, 0x5a);
				let sent = tx.send(udp::Transmit::new(to, 1200));
				let (allocs, deallocs) = counted();
				sent.expect("send");
				stage_allocs += allocs;
				stage_deallocs += deallocs;
			}
			(acquires, stage_allocs, stage_deallocs)
		})
		.expect("worker");

	assert_eq!(stage_allocs, 0, "staging {SENDS} four-datagram sends allocated");
	assert_eq!(stage_deallocs, 0, "staging {SENDS} four-datagram sends deallocated");
	assert!(
		acquires <= SENDS,
		"acquire plus pump made {acquires} allocations over {SENDS} sends, more than one each"
	);
}

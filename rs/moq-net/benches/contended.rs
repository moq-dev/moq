//! Threaded benchmarks run only in wall-clock measurements.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]
#![expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "measure elapsed wall time across writer threads"
)]

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant as WallInstant};

use bytes::Bytes;
use moq_net::{broadcast, cache, frame::Frame};
use swole::{Iterations, bench};

mod track_setup;
use track_setup::{CACHE_CAPACITY, PAYLOAD, at, timed};

/// Concurrent publishers sharing one relay-style cache pool.
const WRITERS: [usize; 4] = [1, 2, 4, 8];

/// Write `iterations` single-frame groups across independent tracks sharing one pool.
fn parallel_write(pool: &cache::Pool, writers: usize, iterations: u64) -> Duration {
	let barrier = Arc::new(Barrier::new(writers + 1));
	std::thread::scope(|scope| {
		let handles: Vec<_> = (0..writers)
			.map(|writer| {
				let pool = pool.clone();
				let barrier = barrier.clone();
				let iterations = iterations / writers as u64 + u64::from((writer as u64) < iterations % writers as u64);
				scope.spawn(move || {
					let mut info = broadcast::Info::default();
					info.pool = pool;
					let broadcast = broadcast::Producer::new(info);
					let track = broadcast.create_track("bench", timed()).unwrap();
					let payload = Bytes::from_static(&[0; PAYLOAD]);
					// Arrive once setup is done, then park until the main thread has stamped the clock.
					barrier.wait();
					barrier.wait();
					for key in 0..iterations {
						let group = track.append_group(Frame::new(at(key), payload.clone())).unwrap();
						group.finish().unwrap();
					}
				})
			})
			.collect();

		// The first wait returns once every writer has built its producer, keeping setup out
		// of the interval. The second releases them, so no write lands before the stamp.
		barrier.wait();
		let start = WallInstant::now();
		barrier.wait();
		for handle in handles {
			handle.join().unwrap();
		}
		start.elapsed()
	})
}

fn shared_pool(writers: usize) -> (cache::Pool, usize) {
	let config = cache::Config::default()
		.with_capacity(CACHE_CAPACITY)
		.with_expiry(cache::DEFAULT_EXPIRY);
	(cache::Pool::new(config), writers)
}

/// Each iteration is one frame write, wherever it landed, so the per-iteration time is already
/// the number to compare across writer counts. Timed by the writers' span, without their setup.
#[bench(args = WRITERS, setup = shared_pool)]
fn track_parallel_write(input: &(cache::Pool, usize), iterations: Iterations) -> Duration {
	let (pool, writers) = input;
	parallel_write(pool, *writers, iterations.get())
}

fn main() {
	swole::main();
}

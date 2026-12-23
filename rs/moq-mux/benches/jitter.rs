//! The jitter buffer swept over track count and a second dimension: how many floors the rate
//! window holds, or how many frames each track has queued.
//!
//! Run with `cargo bench -p moq-mux --bench jitter`.
use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use moq_net::Timestamp;
use swole::bench;

#[path = "../src/jitter.rs"]
#[expect(
	dead_code,
	reason = "the bench compiles the private module from source and uses only part of it"
)]
mod jitter;

/// The paused clock the buffer runs on.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.start_paused(true)
		.build()
		.unwrap()
});

/// A track count and a second dimension, named `<tracks>/<n>`.
#[derive(Clone, Copy)]
struct Case {
	tracks: u16,
	n: u64,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.tracks, self.n)
	}
}

/// Every track count against each of `ns`.
fn cases(ns: [u64; 3]) -> Vec<Case> {
	[1u16, 4, 16, 64]
		.into_iter()
		.flat_map(|tracks| ns.map(|n| Case { tracks, n }))
		.collect()
}

/// Every track sends a frame a second as it decodes, for as many two-second steering steps as
/// fill the rate window with `floors`, each step measuring every track heard.
async fn steer(tracks: u16, floors: u64) -> u64 {
	let start = kio::clock::now();
	let mut buffer = jitter::Buffer::new(Duration::from_millis(500));
	buffer.expect(1..=tracks);
	let waiter = kio::Waiter::noop();
	for second in 0..floors * 2 {
		let at = start.saturating_add(Duration::from_secs(second));
		tokio::time::advance(at.saturating_duration_since(kio::clock::now())).await;
		for track in 1..=tracks {
			let arrival = jitter::Arrival {
				arrived: at,
				read: at,
				deadline_floor: None,
				decode: Timestamp::from_millis(second * 1_000).unwrap().try_into().unwrap(),
				restart: 0,
				sync: true,
				leading: false,
				bytes: 0,
				delivered: Default::default(),
				item: (),
			};
			buffer.push(track, arrival).unwrap();
		}
		while buffer.poll_next(&waiter).is_ready() {}
	}
	buffer.dropped()
}

#[bench(args = cases([10, 100, 300]))]
fn jitter_steering(case: Case) {
	assert_eq!(RUNTIME.block_on(steer(case.tracks, case.n)), 0);
}

/// One fill drains every track's available backlog before polling output.
#[bench(args = cases([16, 64, 256]))]
fn jitter_acquisition(case: Case) {
	let Case { tracks, n: frames } = case;
	RUNTIME.block_on(async {
		let start = kio::clock::now();
		let mut buffer = jitter::Buffer::new(Duration::from_millis(500));
		buffer.expect(1..=tracks);
		for track in 1..=tracks {
			for frame in 0..frames {
				buffer
					.push(
						track,
						jitter::Arrival {
							arrived: start,
							read: start,
							deadline_floor: None,
							decode: Timestamp::from_millis(frame * 20).unwrap().try_into().unwrap(),
							restart: 0,
							sync: frame % 15 == 0,
							leading: false,
							bytes: 0,
							delivered: Default::default(),
							item: (),
						},
					)
					.unwrap();
			}
		}
		let _ = std::hint::black_box(buffer.poll_next(&kio::Waiter::noop()));
	})
}

/// An independent identity acquires while the old tracks still hold their tail.
#[bench(args = cases([16, 64, 256]))]
fn jitter_handoff(case: Case) {
	let Case { tracks, n: frames } = case;
	RUNTIME.block_on(async {
		let start = kio::clock::now();
		let mut buffer = jitter::Buffer::new(Duration::from_millis(500));
		buffer.expect(1..=tracks);
		for identity in 0..2 {
			if identity == 1 {
				let keys = tracks + 1..=2 * tracks;
				buffer.expect(keys.clone());
				buffer.start(keys.clone(), keys);
			}
			for track in 1..=tracks {
				for frame in 0..frames {
					buffer
						.push(
							identity * tracks + track,
							jitter::Arrival {
								arrived: start,
								read: start,
								deadline_floor: None,
								decode: Timestamp::from_millis(u64::from(identity) * 10_000 + frame * 20)
									.unwrap()
									.try_into()
									.unwrap(),
								restart: 0,
								sync: frame % 15 == 0,
								leading: false,
								bytes: 0,
								delivered: Default::default(),
								item: (),
							},
						)
						.unwrap();
				}
			}
			let _ = std::hint::black_box(buffer.poll_next(&kio::Waiter::noop()));
		}
		tokio::time::advance(Duration::from_secs(1)).await;
		if let std::task::Poll::Ready(Ok(ready)) = buffer.poll_pending(&kio::Waiter::noop()) {
			buffer.commit(ready).unwrap();
		}
		assert!(buffer.is_committed());
	})
}

/// Admission reads one time window, independent of the backlog still held by each source.
#[bench(args = cases([64, 256, 1_024]))]
fn jitter_admission(case: Case) -> usize {
	let Case { tracks, n: backlog } = case;
	RUNTIME.block_on(async {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = jitter::Buffer::new(delay);
		buffer.expect(1..=tracks);
		let frame = |decode| jitter::Arrival {
			arrived: start,
			read: kio::clock::now(),
			deadline_floor: None,
			decode: Timestamp::from_millis(decode).unwrap().try_into().unwrap(),
			restart: 0,
			sync: true,
			leading: false,
			bytes: 0,
			delivered: Default::default(),
			item: (),
		};
		for track in 1..=tracks {
			buffer.push(track, frame(0)).unwrap();
		}
		tokio::time::advance(delay).await;
		while buffer.poll_next(&kio::Waiter::noop()).is_ready() {}
		let mut read = 0;
		for track in 1..=tracks {
			for next in 1..=backlog {
				if buffer.full(&track, &kio::Waiter::noop()) {
					break;
				}
				buffer.push(track, frame(next * 20)).unwrap();
				read += 1;
			}
		}
		read
	})
}

/// How many frames [`jitter_jump`] pushes.
const LAGGING: u64 = 64;

/// How many 20 ms frames [`frame`] puts in a group.
const GROUP: u64 = 5;

fn frame(at: kio::clock::Instant, decode: u64, restart: u64) -> jitter::Arrival<()> {
	jitter::Arrival {
		arrived: at,
		read: at,
		deadline_floor: None,
		decode: Timestamp::from_millis(decode).unwrap().try_into().unwrap(),
		restart,
		sync: decode.is_multiple_of(GROUP * 20),
		leading: false,
		bytes: 0,
		delivered: Default::default(),
		item: (),
	}
}

/// Every track but track 0 has crossed a timestamp jump, with `n` frames queued past it.
fn jumped(case: Case) -> jitter::Buffer<u16, ()> {
	let Case { tracks, n: frames } = case;
	RUNTIME.block_on(async {
		let delay = Duration::from_millis(500);
		let mut buffer = jitter::Buffer::new(delay);
		buffer.expect(0..=tracks);
		let start = kio::clock::now();
		for track in 0..=tracks {
			buffer.push(track, frame(start, 0, 0)).unwrap();
		}
		tokio::time::advance(delay).await;
		while buffer.poll_next(&kio::Waiter::noop()).is_ready() {}
		let now = kio::clock::now();
		// The first group chooses the clock past the jump, and the rest queue on it.
		for queued in [0..GROUP + 1, GROUP + 1..frames] {
			for track in 1..=tracks {
				for next in queued.clone() {
					let push = buffer.push(track, frame(now, 100_000 + next * 20, 1)).unwrap();
					assert_eq!(push, jitter::Push::Queued);
				}
			}
			assert!(buffer.poll_next(&kio::Waiter::noop()).is_pending());
		}
		assert_eq!(buffer.dropped() + buffer.trimmed(), 0);
		buffer
	})
}

/// The track that has not reached the jump yet sends on, still on the clock before it.
#[bench(args = cases([16, 256, 1_024]), setup = jumped)]
fn jitter_jump(mut buffer: jitter::Buffer<u16, ()>) -> jitter::Buffer<u16, ()> {
	RUNTIME.block_on(async {
		let now = kio::clock::now();
		for next in 0..LAGGING {
			let push = buffer.push(0, frame(now, 300 + next, 0)).unwrap();
			assert_eq!(push, jitter::Push::Queued);
		}
		let decode = Timestamp::from_millis(300).unwrap().try_into().unwrap();
		let due = buffer.projected(&0, 0, decode);
		assert!(
			due.is_some() && due == buffer.at(0, decode),
			"left the clock before the jump"
		);
	});
	buffer
}

fn main() {
	swole::main();
}

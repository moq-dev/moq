//! What opening a stream costs a session, over its open streams and its waiting opens.
//!
//! A session out of the peer's stream credit queues its opens, and each one that waits may
//! reset the lowest-ranked open stream to make room. Here every waiting open belongs to its
//! own subscription, all tied, and none outranks a stream it may reset, so the counts hold
//! still while a step repeats. A walk over either shows up as a slope over its axis:
//!
//! - `opens_wait`: the last open in line is polled again and stays pending.
//! - `opens_cycle`: the peer returns a stream, which the next in line opens and finishes
//!   before waiting again at the back.
//! - `opens_free`: a stream opens and finishes with credit to spare and nothing waiting.
//! - `opens_steer`: one subscription holding every open stream moves priority.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench opens`.

use std::fmt;

use moq_net::fuzz::OpenBench;
use swole::bench;

const OPEN: [usize; 3] = [1, 32, 1024];
const WAITING: [usize; 3] = [1, 32, 1024];

/// Named `open=<open>/waiting=<waiting>`.
#[derive(Clone, Copy)]
struct Line {
	open: usize,
	waiting: usize,
}

impl fmt::Display for Line {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "open={}/waiting={}", self.open, self.waiting)
	}
}

fn lines() -> Vec<Line> {
	OPEN.into_iter()
		.flat_map(|open| WAITING.map(|waiting| Line { open, waiting }))
		.collect()
}

fn line(case: Line) -> OpenBench {
	let bench = OpenBench::new(case.open, case.waiting);
	assert_eq!(bench.open(), case.open, "waiting resets nothing");
	bench
}

fn idle(open: usize) -> OpenBench {
	OpenBench::new(open, 0)
}

#[bench(args = lines(), setup = line, items = |_: Line| 1)]
fn opens_wait(bench: &mut OpenBench) {
	bench.poll()
}

#[bench(args = lines(), setup = line, items = |_: Line| 1)]
fn opens_cycle(bench: &mut OpenBench) {
	bench.cycle()
}

#[bench(args = OPEN, setup = idle, items = |_: usize| 1)]
fn opens_free(bench: &mut OpenBench) {
	bench.free()
}

#[bench(args = OPEN, setup = idle, items = |_: usize| 1)]
fn opens_steer(bench: &mut OpenBench) {
	bench.steer()
}

fn main() {
	swole::main();
}

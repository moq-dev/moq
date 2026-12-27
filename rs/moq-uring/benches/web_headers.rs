//! The cost of ready stream headers against independently stalled headers.

#[cfg(uring)]
use std::fmt;

#[cfg(uring)]
use swole::bench;

#[cfg(uring)]
#[expect(dead_code, reason = "the benchmark drives the fixture directly")]
#[path = "../tests/integration/web_headers.rs"]
mod headers;
#[cfg(uring)]
#[path = "../tests/integration/support.rs"]
mod support;

/// Streams holding partial headers against ready uni and bi streams of each kind.
#[cfg(uring)]
#[derive(Clone, Copy)]
struct Case {
	pending: usize,
	ready: usize,
}

#[cfg(uring)]
impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "pending-{}/ready-{}", self.pending, self.ready)
	}
}

#[cfg(uring)]
fn cases() -> Vec<Case> {
	[0, 64, 256]
		.into_iter()
		.flat_map(|pending| [1, 16].map(|ready| Case { pending, ready }))
		.collect()
}

#[cfg(uring)]
fn fixture(case: Case) -> headers::Fixture {
	headers::Fixture::new(case.pending, case.ready)
}

/// Times only the served rounds: the worker, certificates, and pending headers are built in setup.
#[cfg(uring)]
#[bench(args = cases(), setup = fixture, items = |case: Case| 2 * case.ready)]
fn web_headers(fixture: &mut headers::Fixture) {
	fixture.round();
}

#[cfg(uring)]
fn main() {
	swole::main();
}

#[cfg(not(uring))]
fn main() {}

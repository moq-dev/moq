//! The cost of ready stream headers against independently stalled headers.

#[cfg(target_os = "linux")]
use std::fmt;

#[cfg(target_os = "linux")]
use swole::bench;

#[cfg(target_os = "linux")]
#[expect(dead_code, reason = "the benchmark drives the fixture directly")]
#[path = "../tests/integration/web_headers.rs"]
mod headers;
#[cfg(target_os = "linux")]
#[path = "../tests/integration/support.rs"]
mod support;

/// Streams holding partial headers against ready uni and bi streams of each kind.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct Case {
	pending: usize,
	ready: usize,
}

#[cfg(target_os = "linux")]
impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "pending-{}/ready-{}", self.pending, self.ready)
	}
}

#[cfg(target_os = "linux")]
fn cases() -> Vec<Case> {
	[0, 64, 256]
		.into_iter()
		.flat_map(|pending| [1, 16].map(|ready| Case { pending, ready }))
		.collect()
}

#[cfg(target_os = "linux")]
fn fixture(case: Case) -> headers::Fixture {
	headers::Fixture::new(case.pending, case.ready)
}

/// Times only the served rounds: the worker, certificates, and pending headers are built in setup.
#[cfg(target_os = "linux")]
#[bench(args = cases(), setup = fixture, items = |case: Case| 2 * case.ready)]
fn web_headers(fixture: &mut headers::Fixture) {
	fixture.round();
}

fn main() {
	swole::main();
}

//! Tests that need JSON consumers, media, or moq-net's `fuzz` module.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

mod hop_limit;
mod ietf_conformance;
mod live_join;
mod lossy;
mod lost_snapshot;
mod lost_window;
mod refresh;
mod restart;
mod serve;
mod snapshot;
mod wide_hop;

#[path = "../../../moq-net/tests/integration/support/mod.rs"]
mod support;

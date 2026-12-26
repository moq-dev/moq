//! Every integration test, linked into one binary.
//!
//! Each `tests/*.rs` file is its own crate that links this package and its
//! dependencies again, so add new integration tests here as a module.
//! `allocations.rs` stays apart because its counting global allocator would
//! apply to every test in the binary.
//!
//! moq-uring is Linux-only, so off Linux the binary builds to nothing rather
//! than compiling io_uring code.
#![cfg(target_os = "linux")]
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

#[cfg(feature = "quic")]
#[macro_use]
#[path = "../../../moq-tokio/tests/contract/mod.rs"]
mod contract;

mod backends;
mod congestion;
mod demux;
mod ecn;
mod endpoint;
mod identity;
mod local_addr;
mod mtu;
mod provider;
mod qlog;
mod receive_credit;
mod session;
mod socket_queues;
mod support;
mod teardown;
mod web;
mod web_headers;
mod workers;

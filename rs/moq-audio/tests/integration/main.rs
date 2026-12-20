//! Every integration test, linked into one binary.
//!
//! Each `tests/*.rs` file is its own crate that links this package and its
//! dependencies again, so add new integration tests here as a module.

#[cfg(feature = "filter")]
mod filter;
mod import;
#[cfg(target_os = "windows")]
mod mediafoundation;
mod playback;
mod roundtrip;

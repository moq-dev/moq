//! MPEG-TS import, export, passthrough, and recovery through the public API.
//!
//! One of a few coarse harnesses, so `rustc` compiles them beside the library's own tests
//! instead of inside that one crate. Add a black-box test here, and one that needs a private
//! item beside it in `src/`.
#![expect(
	deprecated,
	reason = "tests end groups without a declared end until 0.23 removes the call"
)]

mod export;
mod import;
mod passthrough;
mod pat;
mod recovery;
mod rtp;
mod si;

#[path = "../support/mod.rs"]
mod support;

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]
#![cfg_attr(not(test), warn(clippy::panic))]
#![cfg_attr(
	not(feature = "async"),
	expect(
		rustdoc::broken_intra_doc_links,
		reason = "the docs link the async-only functions, which a poll-only build leaves out"
	)
)]

//! Media muxers and demuxers for MoQ.
//!
//! Sits between [`moq_net`] (pub/sub transport) and [`hang`] (media
//! catalog). Takes containerized media in, produces a moq broadcast,
//! and the other way around.
//!
//! - [`container`](mod@container) holds one submodule per container
//!   format. Each describes how media frames are packaged on the wire,
//!   and some also handle the corresponding file or stream format.
//! - [`codec`] holds one submodule per codec. Each parses the codec's
//!   configuration record and provides an importer that publishes a
//!   raw bitstream to a broadcast.
//! - [`catalog`] publishes and subscribes to the broadcast catalog,
//!   the JSON manifest listing every track and how to decode it.
//! - [`import`](mod@import) is the front door for callers who only have
//!   a format string. It picks the right concrete importer for you.
//! - [`select`] picks which renditions of a broadcast to keep, on either
//!   the import or the consume side.
//! - [`Pacer`] maps each exported frame's media timestamp to the wall-clock
//!   instant it should be delivered at, for byte streams whose spacing is
//!   part of the format (MPEG-TS).
//! - [`sync`] holds a broadcast's tracks on one playout clock without letting a slow one stall the rest.
//! - [`rate`] turns bandwidth grants into stable media bitrate targets shared
//!   by audio, video, and transcode senders.
//! - [`follow`] follows a broadcast across the publisher identities that
//!   serve it, for a reader that restarts on each one.
//! - [`Linger`] keeps a cleanly ended broadcast up for a fixed time, so a
//!   subscriber that arrives after the end still gets its tail.
//! - [`Ingest`] is how a protocol gateway publishes what it ingests: max age,
//!   allocator, and linger.
//!
//! The `poll_*` methods are always available. Enable the `async` feature for their generated
//! async wrappers and the async constructors with no poll of their own; it is off by default.

// The support `tests/` shares with the private tests names this crate as they do.
#[cfg(test)]
extern crate self as moq_mux;

#[cfg(any(test, feature = "_fuzz"))]
mod allocation;
pub mod catalog;
mod clock;
pub mod codec;
pub mod container;
mod error;
pub mod estimate;
pub mod follow;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
pub mod import;
mod ingest;
mod jitter;
pub mod json;
mod linger;
mod pace;
pub mod rate;
pub mod report;
pub mod select;
mod source;
mod start;
mod stats;
pub mod sync;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub use clock::Clock;
pub use error::*;
pub use ingest::{Ingest, Stop};
pub use linger::Linger;
pub use pace::Pacer;
pub use source::{Binding, Source};

/// What a [`Binding`] hands out: its status, and the track opener awaited through [`kio::Pending`].
pub mod binding {
	pub use crate::source::{Open, Status};
}

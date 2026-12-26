//! The low-level encoding for the moq-lite specification.
//!
//! You should not use this module directly; see [crate] for the high-level API.
//!
//! Specification: [<https://github.com/moq-dev/drafts>]

#![cfg_attr(
	not(feature = "async"),
	expect(
		dead_code,
		unused_imports,
		reason = "private codec entry points remain testable when their session callers are absent"
	)
)]

#[cfg(all(test, feature = "async"))]
mod accounting_model;
mod announce;
mod auth;
#[cfg(test)]
mod bounds_tests;
mod compress;
#[cfg(test)]
mod corpus;
mod datagram;
pub(crate) mod error;
mod fetch;
mod goaway;
mod group;
mod identity;
pub(crate) mod ietf;
mod info;
#[cfg(feature = "async")]
pub(crate) mod link;
pub mod message;
#[cfg(all(test, feature = "async"))]
mod meta_tests;
mod parameters;
mod path;
pub(crate) mod priority;
mod probe;
#[cfg(feature = "async")]
mod publisher;
#[cfg(all(feature = "async", feature = "_kixel"))]
pub(crate) mod push;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub use publisher::{CoverageBench, UpdateBench};
#[cfg(all(feature = "async", feature = "_fuzz"))]
pub use publisher::{GrantBench, RequestBench};
#[cfg(feature = "async")]
pub(crate) mod replay;
#[cfg(feature = "async")]
mod session;
mod setup;
mod stream;
mod subscribe;
#[cfg(feature = "async")]
mod subscriber;
#[cfg(all(feature = "async", feature = "_fuzz"))]
pub use subscriber::{ClaimBench, ClaimShape};
#[cfg(all(test, feature = "async"))]
pub(crate) mod test_transport;
mod track;
mod tracks;
mod version;
#[cfg(feature = "async")]
mod via;

pub use announce::*;
pub use auth::*;
pub(crate) use compress::*;
pub use datagram::*;
pub use fetch::*;
pub use goaway::*;
pub use group::*;
pub use info::*;
pub use message::Message;
pub use parameters::*;
pub use path::*;
pub use probe::*;
#[cfg(feature = "async")]
use publisher::*;
#[cfg(feature = "async")]
pub(super) use session::*;
pub use setup::*;
pub use stream::*;
pub use subscribe::*;
#[cfg(feature = "async")]
use subscriber::*;
// A link's push service moves groups without a session.
#[cfg(all(feature = "async", feature = "_kixel"))]
pub(crate) use publisher::GroupWriter;
// So does its ingest, which the fuzz harness drives directly too.
#[cfg(all(feature = "async", any(test, feature = "_fuzz", feature = "_kixel")))]
pub(crate) use subscriber::FrameIngest;
pub use track::*;
pub use tracks::*;
pub use version::Version;
#[cfg(feature = "async")]
use via::{Answers, Hear, Tell, poll_past};

#[cfg(all(test, feature = "async"))]
pub(crate) use publisher::accounting_model::scheduled;

#[cfg(test)]
mod registry;

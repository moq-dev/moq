#![warn(missing_docs)]
#![expect(clippy::undocumented_unsafe_blocks, reason = "frozen 0.22 crate")]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

//! C bindings for [`moq_net`].
//!
//! Provides a C-compatible API for real-time pub/sub over QUIC.
//!
//! ## Concepts
//!
//! - **Session**: Network connection to a MoQ relay, or one accepted by a server
//! - **Origin**: Collection of broadcasts
//! - **Broadcast**: Container for tracks
//! - **Track**: Named stream of groups
//! - **Group**: Collection of frames
//! - **Frame**: Sized payload with timestamp
//!
//! ## Error Handling
//!
//! All functions return negative error codes on failure or non-negative values on success.
//! Resources are managed through opaque integer handles that must be explicitly closed.

mod api;
mod audio;
mod auth;
mod bandwidth;
mod client;
mod consume;
mod datagram;
mod decode;
mod encoder;
mod error;
mod ffi;
mod id;
mod join;
mod origin;
mod publish;
mod server;
mod session;
mod state;
mod task;
mod video;

pub use api::*;
pub use audio::*;
pub use auth::*;
pub use bandwidth::*;
pub use datagram::*;
pub use decode::{moq_decode_gap, moq_decode_read_kind, moq_decode_start};
pub use encoder::*;
pub use error::*;
pub use ffi::{moq_follow_callback, moq_state_callback, moq_status_callback};
pub use id::*;
pub use video::*;

pub(crate) use client::*;
pub(crate) use consume::*;
pub(crate) use origin::*;
pub(crate) use publish::*;
pub(crate) use server::*;
pub(crate) use session::*;
pub(crate) use state::*;

#[cfg(test)]
mod test;

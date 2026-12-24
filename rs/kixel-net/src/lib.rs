//! # kixel-net: Media-agnostic networking primitives and sans-IO path-vector router
//!
//! `kixel-net` owns the shared networking foundation below `moq-net` and future services:
//!
//! - [`path`]: segment-aware [`Path`], [`Prefix`], and [`Prefixes`] sets.
//! - [`identity`]: stream [`Identity`] values that stay stable across routes.
//! - [`node`]: [`NodeId`] identifiers for origins and session peers.
//! - [`rate`]: typed [`Rate`] values in bits per second.
//! - [`clock`]: caller-supplied [`clock::Instant`] and deadline queues.
//! - [`transport`]: poll-native transport traits, wire/metrics counters, and an in-memory transport.
//! - [`auth`]: prefix-scoped [`auth::Grant`] and [`auth::Token`] credentials.
//! - [`goaway`]: graceful session drain signaling ([`goaway::Goaway`]).
//! - [`route`]: sans-IO path-vector [`route::Router`] and per-origin [`route::Node`].
//! - [`link`]: the [`ALPN`] protocol, multiplexing byte streams, datagrams, and MoQ over one connection.
//! - [`stream`]: 1:1 byte-stream tunnels over a [`link`], dialed by path.
//!
//! ## Features
//!
//! The `async` feature, off by default, enables the async transport and kio helpers.
//! Without it, the sans-IO router, poll traits, and core types compile without a
//! native runtime.

#![warn(missing_docs)]
#![cfg_attr(not(feature = "unsafe"), forbid(unsafe_code))]

pub mod auth;
pub mod clock;
mod few;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
pub mod goaway;
pub mod identity;
pub mod link;
pub mod node;
pub mod path;
pub mod rate;
pub mod route;
pub mod stream;
pub mod transport;
mod wire;

#[cfg(feature = "_wire")]
pub use few::Few;
pub use identity::{Identity, InvalidIdentity};
pub use node::NodeId;
pub use path::{InvalidPrefix, Path, Prefix, Prefixes};
pub use rate::Rate;

/// The protocol a [`link`] runs, as ALPN or a WebTransport subprotocol names it.
///
/// Over a WebSocket, qmux carries it as `qmux-01.kixel-00-wip`. It is a work in progress:
/// both ends must run the same build.
pub const ALPN: &str = "kixel-00-wip";

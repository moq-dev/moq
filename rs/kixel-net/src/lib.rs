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
//!
//! ## Features
//!
//! The `async` feature, off by default, enables the async transport and kio helpers.
//! Without it, the sans-IO router, poll traits, and core types compile without a
//! native runtime.
//!
//! The private `_kixel` feature adds the `link`, `stream`, and `datagram` modules, which run the unpublished
//! `kixel-00-wip` protocol. They are exempt from semver outside the moq crates: any release may break other users of them.

#![warn(missing_docs)]
#![cfg_attr(not(feature = "unsafe"), forbid(unsafe_code))]

pub mod auth;
pub mod clock;
#[cfg(feature = "_kixel")]
pub mod datagram;
#[cfg(not(feature = "_kixel"))]
#[expect(dead_code, unused_imports, reason = "only `_kixel` exposes it")]
mod datagram;
mod few;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
pub mod goaway;
pub mod identity;
#[cfg(feature = "_kixel")]
pub mod link;
#[cfg(not(feature = "_kixel"))]
#[expect(dead_code, unused_imports, reason = "only `_kixel` exposes it")]
mod link;
pub mod node;
pub mod path;
pub mod rate;
pub mod route;
#[cfg(feature = "_kixel")]
pub mod stream;
#[cfg(not(feature = "_kixel"))]
#[expect(dead_code, unused_imports, reason = "only `_kixel` exposes it")]
mod stream;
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
/// Over TLS or WebSocket, QMux carries it as `qmux-02.kixel-00-wip` or
/// `qmux-01.kixel-00-wip`. The link protocol is a work in progress, so both
/// ends must run the same build.
#[cfg(feature = "_kixel")]
pub const ALPN: &str = "kixel-00-wip";

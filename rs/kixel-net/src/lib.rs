//! # kixel-net: Media-agnostic networking primitives and sans-IO path-vector router
//!
//! `kixel-net` owns the shared networking foundation below `moq-net` and future services:
//!
//! - [`path`]: segment-aware [`Path`], [`Prefix`], and [`Prefixes`] sets.
//! - [`identity`]: stream [`Identity`] values that stay stable across routes.
//! - [`node`]: [`NodeId`] identifiers for origins and session peers.
//! - [`rate`]: typed [`Rate`] values in bits per second.
//! - [`clock`]: caller-supplied [`clock::Instant`] and poll-based [`clock::Driver`].
//! - [`transport`]: poll-native transport traits, wire/metrics counters, and an in-memory transport.
//! - [`probe`]: sender-side bandwidth probing target shared with transports.
//! - [`auth`]: prefix-scoped [`auth::Grant`] and [`auth::Token`] credentials.
//! - [`goaway`]: graceful session drain signaling ([`goaway::Goaway`]).
//! - [`route`]: sans-IO path-vector [`route::Router`] and per-origin [`route::Node`].
//!
//! ## Features
//!
//! The `async` feature, off by default, enables `clock::run` and the async transport/kio
//! helpers. Without it, the sans-IO router, poll traits, and core types compile without a
//! native runtime.

#![warn(missing_docs)]

pub mod auth;
pub mod clock;
pub mod goaway;
pub mod identity;
pub mod node;
pub mod path;
pub mod probe;
pub mod rate;
pub mod route;
pub mod transport;

pub use identity::{Identity, InvalidIdentity};
pub use node::NodeId;
pub use path::{InvalidPrefix, Path, Prefix, Prefixes};
pub use rate::Rate;

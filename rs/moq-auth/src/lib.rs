//! The authorization contract for Media over QUIC.
//!
//! A relay asks one question per session, "may this connect?", and this crate holds
//! every piece of the answer:
//!
//! - [`Request`], [`Grant`], and [`Refusal`]: the JSON a relay POSTs to an auth server on
//!   [`Event::Connect`], [`Event::Attach`], [`Event::Revalidate`], and [`Event::End`], and what comes back.
//! - [`lease::Producer`] / [`lease::Consumer`]: the handle a session holds for its
//!   grant, so whoever runs the accept loop decides how, in process or over HTTP.
//! - [`Client`]: drives a lease over HTTP against `--auth-url` or over a custom transport.
//! - [`guard`]: admits standalone gateway operations and holds them to a live grant lease.
//! - `serve::Server` (the `serve` feature): the reference server behind `moq auth serve`, holding the
//!   policy a relay used to: keys, public rules, an mTLS grant, tiers, and limits.
//! - [`Claims`], [`Key`], and [`KeySet`]: JWT claims and the keys that sign and verify them.
//!   Pass the signed JWT in `tokens`. With no JWT in the URL, `moq-tokio` sends the first
//!   token in SETUP when the negotiated version supports it. If any offered version needs
//!   the URL fallback, the client also sets `?jwt=` before dialing.
//!   Use `moq auth generate|sign|verify` from the CLI.
//!
//! Grants and claims name paths with [`Prefixes`] from `moq-net`, re-exported here:
//! `foo` is `foo` and everything beneath it, and the empty prefix is everything. A grant
//! holds no wildcard: a [`Prefix`] refuses `foo/**`, `**`, and `*`. Until the next two
//! version migrations, a token, key scope, or [`Grant`] is written with each prefix as
//! the subtree pattern releases before 0.22 read, `foo/**` or `**`, and reads one back
//! as its prefix; any other wildcard there is refused. A grant's `dial` and `accept`, and
//! any `push` and `listen`, stay bare.
//! Each role is an [`Access`]: its prefixes, and optionally a bitrate cap, a [`Rate`]. A
//! [`Grant`]'s publish role is a [`Publish`], which may also withhold hidden paths.
//!
//! The lease `poll_*` methods are always available. Enable the `async` feature for their
//! generated async wrappers (`changed`, `closed`, and `revalidate_requested`) and
//! `lease::Consumer::reported`; `client` and `serve` enable it.

#![warn(missing_docs)]
#![cfg_attr(not(test), warn(clippy::panic))]

mod access;
mod algorithm;
mod claims;
#[cfg(test)]
mod corpus;
mod crypto;
mod error;
mod fs;
/// Test support for the `fuzz/` harness: the target bodies and their seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
mod generate;
mod grant;
mod key;
mod key_id;
pub mod path;
mod rate;
mod request;
mod set;
mod token_id;
mod wire;

#[cfg(feature = "async")]
pub mod guard;
pub mod lease;
pub mod refusal;
pub use refusal::Refusal;
#[cfg(feature = "serve")]
pub mod serve;
pub mod tier;

/// The authorization lease client and its transport.
#[cfg(feature = "client")]
pub mod client;

pub use access::*;
pub use algorithm::*;
pub use claims::*;
#[cfg(feature = "client")]
pub use client::{Client, TraceContext};
pub use error::*;
pub use grant::*;
pub use key::*;
pub use key_id::*;
pub use moq_net::{InvalidPrefix, Prefix, Prefixes};
pub use rate::*;
pub use request::*;
pub use set::*;
pub use token_id::*;

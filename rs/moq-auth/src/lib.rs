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
//! - [`Claims`], [`SigningKey`], and [`VerifyingSet`]: JWT claims and the keys that sign and verify them.
//!   Pass the signed JWT in `tokens`. With no JWT in the URL, `moq-tokio` sends the first
//!   token in SETUP when the negotiated version supports it. If any offered version needs
//!   the URL fallback, the client also sets `?jwt=` before dialing.
//!   Use `moq auth generate|sign|verify` from the CLI.
//!
//! Grants and claims name paths with [`Prefixes`] from `moq-net`, re-exported here:
//! `foo` is `foo` and everything beneath it, and the empty prefix is everything. A grant
//! holds no wildcard. Tokens, key scopes and [`Grant`]s write bare prefixes. For
//! compatibility with 0.22, their `publish` and `subscribe` roles also read `foo/**`
//! as `foo` and `**` as `""`. Other wildcards are refused.
//! Each role is an [`Access`]: its prefixes, and optionally a bitrate cap, a [`Rate`]. A
//! [`Grant`]'s publish role is a [`Publish`], which may also withhold hidden paths.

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

// Enumerated rather than globbed, so the root surface is a deliberate list and a
// new `pub` item in these modules doesn't silently join it.
pub use access::Access;
pub use algorithm::Algorithm;
pub use claims::{Claims, Permissions, Scope};
#[cfg(feature = "client")]
pub use client::{Client, TraceContext};
pub use error::{Error, KeyError, Result};
pub use grant::{Grant, Link, Publish};
pub use key::{EllipticCurve, Jwk, KeyMaterial, KeyOperation, RsaPrivateKey, RsaPublicKey, SigningKey, VerifyingKey};
pub use key_id::{KeyId, KeyIdError};
pub use moq_net::{InvalidPrefix, Prefix, Prefixes};
pub use rate::{InvalidRate, Rate};
pub use request::{Bytes, Event, Peer, Request, Role, Token, Transport};
pub use set::VerifyingSet;
pub use token_id::{TokenId, TokenIdError};

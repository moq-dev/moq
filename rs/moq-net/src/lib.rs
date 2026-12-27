//! # moq-net: Media over QUIC networking layer
//!
//! `moq-net` is the networking layer for Media over QUIC: real-time pub/sub with built-in
//! caching, fan-out, and prioritization, on top of QUIC. Sub-second latency at massive scale.
//! At session setup it negotiates one of two wire protocols: the simplified `moq-lite`
//! protocol (the default) or the full IETF `moq-transport` protocol.
//!
//! **0.22.x**. Install with `cargo add moq-net --features async` to use `.await`.
//!
//! ## Publish and read a track in memory
//!
//! A failed group leaves a gap. Continue with the next group, but propagate a failure
//! from the subscription itself.
//!
//! ```
//! # #[cfg(feature = "async")]
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! use moq_net::{broadcast, frame::Frame, Timestamp};
//!
//! let broadcast = broadcast::Info::new().produce();
//! let track = broadcast.create_track("chat", None).expect("unused name");
//! let mut reader = track.subscribe(None);
//! let group = track.append_group(Frame::new(Timestamp::unscaled(0), "hello"))?;
//! group.finish_at(1)?;
//! let _finished = track.finish()?;
//!
//! # let mut messages = Vec::new();
//! while let Some(mut group) = reader.recv_group().await? {
//!     while let Ok(Some(frame)) = group.read_frame().await {
//!         println!("{}", String::from_utf8_lossy(&frame.payload));
//! #       messages.push(frame.payload);
//!     }
//! }
//! # assert_eq!(messages, ["hello"]);
//! # Ok::<(), moq_net::Error>(())
//! # }).unwrap();
//! ```
//!
//! ## Features
//! The `async` feature, off by default, enables the generated async wrappers for the `poll_*`
//! methods, the announcement `Stream` adapter, `clock::run`, and the Lite/IETF sessions
//! (`Client`, `Server`, `Session`, and the session `Driver`). Without it, use the model's
//! `poll_*` methods and [`origin::Driver`] with explicit time. Origin serving stays available
//! without a native runtime; no executor or clock is chosen by the model.
//!
//! ## API
//! The API is built around Producer/Consumer pairs, with the hierarchy:
//! - [origin::Consumer]: A collection of [broadcast::Consumer]s, produced by one or more sessions.
//! - [broadcast::Consumer]: A collection of [track::Consumer]s, produced by a single publisher.
//! - [track::Consumer]: A collection of [group::Info]s, delivered out-of-order until expired.
//! - [group::Info]: A collection of [frame::Info]s, delivered in order until cancelled.
//! - [frame::Info]: Chunks of data with an upfront size.
//!
//! Each level lives in its own module (`broadcast`, `track`, `group`, `frame`, `origin`,
//! `announce`) that owns the short `Producer` / `Consumer` / `Info` names.
//!
//! [`meta`] reads a track's groups and each frame's header without the payload, as a
//! subscription of its own beside payload subscriptions ([`broadcast::Consumer::meta`]).
//!
//! Traffic counters for the levels above live in [`stats`]: build a [`stats::Registry`]
//! and hand each session a [`stats::Session`] via `Client::with_stats` /
//! `Server::with_stats`. Publishing the counters as MoQ broadcasts lives in the
//! `moq-stats` crate.
//!
//! ## Wire invariants
//! - **Stream identities**: a subscription stays on its starting identity while that identity
//!   has a route, even after a newer route wins the path. When none remains, it ends with an
//!   error (never a clean end, never stitched onto another identity). A clean end means only a
//!   deliberate publisher finish; apps restart on announcements, never request errors.
//! - **Live position**: largest group / live edge comes only from an open upstream
//!   subscription (`SUBSCRIBE_OK`); a copy with none open waits, and a partial group hit still
//!   asks upstream for missing frames.
//! - **Group expiry**: groups never overlap in time. Transport timestamps within a group never
//!   decrease. Payload formats can carry presentation offsets for B-frames. Expire a group by
//!   timestamp (from `GROUP_END` once whole, else lowest timestamp known in any higher group)
//!   and by wall clock once its successor arrived longer ago than the budget. On a time-keyed
//!   copy, the largest group upstream reported is a live edge too, before it lands. The latest
//!   group never expires.
//! - **Route switch**: for the same identity, split at one boundary (largest group any copy
//!   holds, past its contiguous frames): the new subscription starts there while the old caps
//!   there and drains below within budget, delivering each frame once from whichever arrives
//!   first.
//!
//! ## Compatibility
//! The API exposes the intersection of features supported by both protocols, intentionally
//! keeping it small rather than polluting it with half-baked features.
//!
//! The library is forwards-compatible with the full IETF specification and supports
//! moq-transport drafts 18+ via version negotiation. Everything will work perfectly,
//! so long as your application uses the API as defined above.
//!
//! For example, there's no concept of "sub-group". When connecting to a moq-transport
//! implementation, we use `sub-group=0` for all frames and silently drop any received
//! frames not in `sub-group=0`. If your application genuinely needs multiple sub-groups,
//! tell me *why* and we can figure something out.
//!
//! ## Producers and Consumers
//! Each level of the hierarchy is split into a Producer / Consumer pair:
//! - The **Producer** is the writer: it appends new state (publishes a broadcast,
//!   starts a group, writes frames, closes a track).
//! - The **Consumer** is a reader: each consumer holds its own independent view
//!   of the producer's state, with its own cursor through the stream.
//!
//! Both halves are cheaply clonable so you can hand out multiple handles. Cloning
//! a consumer creates another reader (each at its own cursor); cloning a producer
//! gives another writer that contributes to the same shared state. Closing the
//! last producer signals consumers that no more updates are coming.
//!
//! ## Driving and time
//! Session and origin drivers never spawn tasks or read the monotonic clock; the
//! wall clock is read only to turn an auth grant's wall-clock expiry into a deadline.
//! Minting an [`Identity`] uses secure randomness. `Client::connect` and
//! `Server::accept` take an initial [`clock::Instant`] and return
//! `(Session, Driver)`. Poll the `Driver` with the current instant and a
//! [`kio::Waiter`], then wake on external activity or at the deadline it
//! returns; `clock::run` does exactly that on tokio or the browser. The last
//! `Session` drop requests closure; dropping the driver cancels it.
//!
//! [`origin::Producer::new`] also returns a producer and driver. Its driver runs
//! route changes, serving, linger, teardown, and the origin's cache expiration.
//! Standalone caches expose [`cache::Pool::poll`]. Frame read/write methods
//! clear their expiration timestamp for the next cleanup pass. Datagram tracks keep a
//! short buffer and no cache; model read/write APIs take no time argument, though a frame write stamps
//! its arrival from the ambient clock ([`frame::Frame::created`]).
//!
//! Both drivers implement [`clock::Driver`]. `moq-uring` drives thread-local
//! transports on its own timer heap. Tests advance time by supplying a later
//! instant.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]
#![cfg_attr(not(test), warn(clippy::panic))]
#![cfg_attr(not(feature = "unsafe"), forbid(unsafe_code))]
// Verus's attribute syntax puts macro attributes on statements in the scale arithmetic's
// proof (`model/time.rs`). Only Verus, which allows unstable features, sets the cfg.
#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]
#![cfg_attr(
	test,
	expect(
		clippy::redundant_closure,
		reason = "`Decode`'s buffer lifetime is a trait parameter, so `T::decode` names one lifetime, and only a closure passes where a test helper takes any"
	)
)]

// Sessions hand out the auth, GOAWAY, and SETUP handles, so without `async` they are
// unobtainable and stay private to the model and wire code that still uses them.
#[cfg(feature = "async")]
pub mod auth;
#[cfg(not(feature = "async"))]
#[expect(dead_code, unused_imports, reason = "async-only")]
mod auth;
#[cfg(feature = "async")]
mod client;
mod coding;
#[cfg(feature = "async")]
mod discovery;
#[cfg(feature = "async")]
mod driver;
mod error;
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub mod fuzz;
#[cfg(feature = "async")]
pub mod goaway;
#[cfg(not(feature = "async"))]
#[expect(dead_code, reason = "async-only")]
mod goaway;
pub(crate) use kixel_net::identity::wire as identity;
mod ietf;
mod ledger;
#[cfg(all(feature = "async", feature = "_kixel"))]
pub mod link;
#[cfg(all(feature = "async", not(feature = "_kixel")))]
#[expect(dead_code, reason = "only `_kixel` exposes it")]
mod link;
mod lite;
#[cfg(any(test, feature = "_loopback"))]
pub mod loopback;
mod model;
pub mod path;
#[cfg(feature = "async")]
mod priority;
#[cfg(feature = "async")]
mod recv;
mod route;
#[cfg(feature = "async")]
pub mod setup;
#[cfg(not(feature = "async"))]
#[expect(dead_code, unused_imports, reason = "async-only")]
mod setup;
#[cfg(feature = "async")]
mod tail;
#[cfg(all(test, feature = "async"))]
mod test_interop;
#[cfg(test)]
mod test_tracing;
mod url;
mod util;
mod version;

pub mod clock;
#[cfg(feature = "async")]
pub mod reconnect;
#[cfg(feature = "async")]
pub mod server;
#[cfg(feature = "async")]
pub mod session;
pub mod stats;
pub mod transport;

#[cfg(feature = "async")]
pub use client::*;
pub use coding::{BoundsExceeded, DecodeError, EncodeError, varint};
#[cfg(feature = "async")]
pub use driver::Driver;
pub use error::*;
#[doc(inline)]
pub use kixel_net::{Identity, InvalidIdentity, NodeId};
pub use model::*;
pub use path::{InvalidPrefix, Path, Prefix, Prefixes};
#[cfg(feature = "async")]
pub use reconnect::Reconnect;
#[cfg(feature = "async")]
pub use server::Server;
#[cfg(feature = "async")]
pub use session::Session;
pub use url::{RedactedUrl, extract_jwt, redact_url};
pub use version::*;

/// This crate's product token, `moq-net-rs/<version>`, which SETUP advertises by default.
///
/// A wrapper prepends its own token, space-separated, outermost first:
/// `format!("moq-ffi/{v} {}", moq_net::IMPLEMENTATION)`.
pub const IMPLEMENTATION: &str = concat!("moq-net-rs/", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
mod registry;

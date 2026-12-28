//! WebRTC for MoQ: a WHIP/WHEP gateway.
//!
//! The gateway bridges WHIP (RFC 9725) and WHEP between WebRTC peers and
//! [`moq_net`] broadcasts. The crate is split along two orthogonal axes
//! so all four combinations can land independently:
//!
//! | | RTP-in (ingest into MoQ) | RTP-out (egress from MoQ) |
//! |---|---|---|
//! | HTTP server | [`whip::accept`] | [`whep::accept`] |
//! | HTTP client | `Client::pull(Pull)` (WHEP) | `Client::publish(Push)` (WHIP) |
//!
//! The two HTTP-client paths and the two HTTP-server paths share a single
//! internal session driver and the same per-codec adapters; the per-direction
//! split lives in the (crate-private) ingest and egress sources.
//!
//! ## Embedding
//!
//! [`Server::bind`] and the two `accept` functions work with no features. Enable
//! any of these default features independently with `default-features = false`:
//!
//! - `server` adds `Server::publish_router` and `Server::subscribe_router` for axum.
//! - `demux` adds `Server::feed` to share a QUIC listener's UDP port via `moq-tokio`.
//! - `client` adds `Client::new(client::Config)` to dial out with reqwest.
//!
//! The bundled routers are unauthenticated: they derive the broadcast name from
//! the request path. To own the HTTP route and authorize requests yourself
//! (resolving the broadcast name from a verified token), skip the routers and
//! call [`whip::accept`] (ingest) / [`whep::accept`] (egress) from your own
//! handler. Return the [`Response::answer`] in your HTTP response, then run
//! [`Response::run`] to drive the media session for its lifetime. To learn when the
//! peer connects, such as to stop counting it as unconnected, take
//! [`Response::connected`] before running it.
//!
//! ## Runtime
//!
//! The bundled routers spawn session drivers on the current tokio runtime. `accept` callers run
//! [`Response::run`] themselves.
//!
//! ## Bitstream gotcha
//!
//! The WebRTC ↔ MoQ shape conversion for H.264 and H.265 is handled by
//! `moq-mux` importers: str0m hands us Annex-B (start-code NALs with inline
//! parameter sets) and that's exactly what the importers want. AV1 uses the
//! shared OBU splitter/importer. Opus, VP8, and VP9 pass through.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

#[cfg(feature = "client")]
pub mod client;
/// Test support for the `fuzz/` harness: the target bodies and their seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
mod rate;
pub mod server;
#[cfg(feature = "test-support")]
pub mod sim;
mod task;

// Implementation detail modules: these carry the WebRTC/str0m plumbing (str0m
// `Rtc`, `Mid`/`Pt`, tokio channels, raw packet buffers) and are deliberately
// crate-private, so the public surface stays `Client`, `Server`,
// `whip`/`whep::accept`, and `Response`.
mod codec;
mod egress;
mod error;
mod ice;
mod ingest;
mod sdp;
mod session;

#[cfg(feature = "client")]
pub use client::{Client, Pull, Push};
pub use error::*;
pub use server::{Response, Server, whep, whip};

#[cfg(all(test, feature = "client", feature = "server"))]
mod tests;

#[cfg(test)]
mod pacing_test;

#[cfg(test)]
mod peer;

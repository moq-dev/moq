//! SRT gateway for MoQ, both directions.
//!
//! Runs an [SRT](https://www.haivision.com/products/srt-secure-reliable-transport/)
//! listener and routes each connection by its stream-id `m=` mode against a
//! [`moq_net::origin::Producer`]:
//!
//! - `m=publish` (the default): demux the MPEG-TS the connection carries with
//!   [`moq_mux`] and publish it into the origin as an ordinary broadcast. The
//!   contribution-ingest analogue of `moq-cli import ... hls` and `moq-webrtc`'s WHIP.
//! - `m=request`: re-mux a broadcast from the origin back to MPEG-TS and stream
//!   it to the caller, so a plain SRT player (VLC, ffmpeg) can watch it.
//!
//! With the `demux` feature, `Server::feed` serves SRT on a QUIC listener's port, from its
//! `moq_tokio::quic::demux::Demux::srt` feed, instead of binding a socket of its own.
//!
//! Set [`Import::mode`] and [`Export::passthrough`] to carry whole multiplexes
//! verbatim. A single-broadcast listener can use [`Server::accept_publish`] or
//! [`Server::accept_play`] to accept callers without a stream ID.
//!
//! Loop on [`Server::accept`], inspect [`Request::resource`] /
//! [`Request::stream_id`] (treat the stream id as a token if you like), then match
//! on the [`Request`]: accept a [`Publish`] into an origin with an [`Import`], or accept a
//! [`Play`] out of one with an [`Export`], at a path of your choosing (or reject it). This is
//! how an embedder (e.g. a relay verifying a JWT and scoping the origin per token)
//! plugs its policy in. It mirrors `moq-tokio`'s `Server` / `Request`.
//!
//! Each connection's wire bytes, the SRT packets without IP and UDP headers, accumulate in the
//! [`Import::wire`] or [`Export::wire`] it was accepted with. Register a clone of it with
//! `moq_net::stats::Session::wire` before accepting to count them in the relay's stats, and keep
//! the guard it returns until the accepting future resolves: dropping it ends the registration.
//!
//! A connection encrypts with the `Import::encryption` or `Export::encryption` it was
//! accepted with, which an embedder may pick per connection from its stream id. A caller whose
//! encryption does not match, or whose AES key is shorter than [`Encryption::key_size`], is
//! refused during the handshake with libsrt's reason, failing with [`Error::Refused`], and the
//! listener keeps serving everyone else. To learn that outcome before the session runs,
//! [`Publish::handshake_encryption`] or [`Play::handshake_encryption`] first, then `serve` the
//! handle it returns.
//!
//! An embedder caps a publisher's bitrate with the [`Import::rate`] it was accepted with, a
//! [`moq_net::bandwidth::Limit`] whose cap may change while the session runs. SRT has no
//! receiver backpressure, so an ingest past the cap plus its burst closes with
//! [`Error::RateLimited`], a reason for the embedder to log, since an established SRT session
//! carries none on the wire. Refuse a caller outright with [`Reject::Forbidden`] instead.
//! [`Export::rate`] caps what a player pulls, or a dial-out restream sends, the same way, but by
//! pacing it and skipping whole groups rather than closing the session.
//!
//! Beyond the listener, [`Client`] is the *dial-out* role: name a remote SRT
//! listener and either [`Client::publish`] a MoQ broadcast to it (restream MoQ
//! out to a remote SRT ingest) or [`Client::pull`] a
//! remote stream into an origin (ingest a remote SRT source). It reuses the same
//! MPEG-TS <-> moq bridge; only the SRT caller transport is new.
//!
//! A command-line interface is provided by the `moq-cli` binary, on top of this
//! library.
//!
//! Pure Rust: SRT is provided by the sans-io `kodecs-srt`, driven on tokio here, with no
//! libsrt or ffmpeg dependency.

#![warn(missing_docs)]

mod dial;
mod error;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
mod health;
mod passphrase;
mod rate;
mod server;
#[cfg(feature = "_sim")]
pub mod sim;
mod srt;
mod ts;

pub use dial::Client;
pub use error::{Error, Refused, Result};
pub use passphrase::{Encryption, KeySize, Passphrase};
pub use server::{Config, Export, Import, Play, Played, Publish, Published, Reject, Request, Server};
pub use ts::ImportMode;
pub use ts::Program;

#[cfg(test)]
mod libsrt;

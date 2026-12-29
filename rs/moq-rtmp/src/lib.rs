//! RTMP / enhanced-RTMP gateway for MoQ: contribution ingest *and* egress.
//!
//! Runs an [RTMP](https://en.wikipedia.org/wiki/Real-Time_Messaging_Protocol)
//! server (the protocol OBS, ffmpeg, and most hardware encoders speak) and
//! bridges it to MoQ in both directions:
//!
//! - **Publish (ingest)**: a client (OBS, ffmpeg) pushes a stream in; we re-wrap
//!   its audio/video messages as FLV tags, demux them with [`moq_mux`], and
//!   publish the result into a [`moq_net::origin::Producer`] as ordinary MoQ
//!   broadcasts. This is the contribution-ingest analogue of `moq-srt`,
//!   `moq-cli import ... hls`, and `moq-webrtc`'s WHIP.
//! - **Play (egress)**: a client (VLC, ffplay, mpv) pulls
//!   `rtmp://host/<app>/<key>`; we subscribe to that broadcast from a
//!   [`moq_net::origin::Consumer`], mux it back to FLV with [`moq_mux`], and stream
//!   the tags down as RTMP. The counterpart to `moq-cli export ... hls`.
//!
//! Both legacy RTMP (H.264 + AAC, plus MP3) and enhanced RTMP (E-RTMP: the HEVC,
//! AV1, VP9, Opus, AC-3, and MP3 FourCC payloads) are supported in each direction,
//! because the codec handling lives entirely in the [`moq_mux`] FLV demuxer/muxer;
//! this crate only translates the RTMP transport. On the play path, enhanced
//! codecs are sent only to clients that advertised the matching FourCC support.
//!
//! Loop on [`Server::accept`], inspect [`Request::app`] / [`Request::stream_key`]
//! (treat the stream key as a token if you like), then match on the [`Request`]:
//! accept a [`Publish`] into an origin, or accept a [`Play`] out of one, at a path
//! of your choosing (or reject it). This is how an embedder (e.g. a relay verifying
//! a JWT and scoping the origin per token) plugs its policy in, with no callback.
//! It mirrors `moq-tokio`'s `Server` / `Request`.
//!
//! Beyond the listener, [`Client`] is the *dial-out* (client) role: connect to a
//! remote RTMP server and either [`publish`](Client::publish) a MoQ broadcast to
//! it (restream MoQ out to Twitch / YouTube / another relay) or
//! [`pull`](Client::pull) a remote stream into an origin (ingest a remote RTMP
//! source). It reuses the same FLV <-> moq-mux plumbing; only the RTMP client
//! transport is new.
//!
//! The two roles combine into a tee: [`Client::forward`] opens a publish at a remote
//! server, and [`Publish::forward`] accepts a client's publish into an origin while
//! relaying its audio, video, and AMF0 script data messages (enhanced-RTMP multitrack
//! included) to that remote as received. Nothing is transcoded, so the remote must take the client's
//! codecs and framing. AMF3 data messages are skipped, as they are by [`Publish::accept`].
//! An [`Isolation`] picks whether the remote outlives a failure of the local broadcast.
//!
//! A command-line interface is provided by the `moq-cli` binary, on top of this
//! library.
//!
//! RTMPS (RTMP over TLS) is supported two ways:
//!
//! - **Let the gateway terminate TLS**: set [`Config::tls`] to
//!   [`Tls::Optional`] with a `rustls::ServerConfig`, and the listener serves
//!   `rtmps://` alongside `rtmp://` on the same port, telling them apart by the
//!   client's first byte. [`Tls::Required`] refuses the plaintext clients and
//!   serves `rtmps://` only.
//! - **Bring your own transport**: accept the connection and complete the TLS
//!   handshake yourself (any [`Stream`]: a `tokio_rustls` stream, a custom
//!   socket, a test pipe), then hand the established stream to [`Request::handshake`].
//!   Useful when an existing TLS terminator, proxy, or non-TCP transport already
//!   owns the socket. For plain TCP use [`Request::handshake_tcp`], which enables
//!   keepalive to reap a play session whose viewer vanished without closing.
//!   For TLS call [`configure_socket`] on the TCP socket before accepting TLS,
//!   optionally wrapping the configured socket in [`Receive`] to pace ingest.
//!
//! Pure Rust: the RTMP handshake, chunk codec, and client and server state machines come from
//! [`kodecs_rtmp`], with no librtmp or ffmpeg dependency.

#![warn(missing_docs)]

use std::time::Duration;

mod cache;
mod dial;
mod error;
mod flv;
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;
mod metadata;
mod receive;
mod server;
#[cfg(test)]
mod test;
mod wire;

/// Have `export` hold each frame for `delay` before releasing it, or as long as its source needs.
#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
fn delayed<S: moq_mux::catalog::Stream>(
	export: moq_mux::container::flv::Export<S>,
	delay: Option<Duration>,
) -> moq_mux::container::flv::Export<S> {
	match delay {
		Some(delay) => export.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay)),
		None => export.with_auto_delay(),
	}
}

pub use cache::HeaderCache;
pub use dial::{Client, Connect, Forward, Message, MessageKind, Pull, Push};
pub use error::{Error, Result};
pub use receive::Receive;
pub use server::{
	Config, Conn, Export, Forwarded, Import, Importer, Isolation, Play, Publish, Published, Request, Server, Stream,
	Tls, configure_socket,
};

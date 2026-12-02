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
//! relaying its audio, video, and script data messages (enhanced-RTMP multitrack
//! included) to that remote as received. Nothing is transcoded, so the remote must take the client's
//! codecs and framing.
//!
//! A command-line interface is provided by the `moq-cli` binary, on top of this
//! library.
//!
//! RTMPS (RTMP over TLS) is supported two ways:
//!
//! - **Let the gateway terminate TLS**: call [`Server::with_tls`] with
//!   [`Tls::Optional`] and a `rustls::ServerConfig`, and the listener serves
//!   `rtmps://` alongside `rtmp://` on the same port, telling them apart by the
//!   client's first byte. [`Tls::Required`] refuses the plaintext clients and
//!   serves `rtmps://` only.
//! - **Bring your own transport**: accept the connection and complete the TLS
//!   handshake yourself (any [`Stream`]: a `tokio_rustls` stream, a custom
//!   socket, a test pipe), then hand the established stream to [`Request::handshake`].
//!   Useful when an existing TLS terminator, proxy, or non-TCP transport already
//!   owns the socket. When that transport is a `TcpStream`, call
//!   [`configure_socket`] on it first: [`Server`] does, and its keepalive is what
//!   reaps a play session whose viewer vanished without closing.
//!
//! Pure Rust: the RTMP handshake, chunk codec, and session state machines come from
//! [`kodecs_rtmp`], with no librtmp or ffmpeg dependency.

#![warn(missing_docs)]

use std::time::Duration;

mod dial;
mod error;
mod flv;
mod metadata;
mod receive;
mod server;

/// Default FLV release delay and stalled-group budget.
const DEFAULT_DELAY: Duration = Duration::from_millis(500);

pub use dial::{Client, Connect, Forward, Pull, Push};
pub use error::{Error, Result};
pub use receive::Receive;
pub use server::{Conn, Export, Import, Play, Publish, Request, Server, Stream, Tls, configure_socket};

#[cfg(test)]
mod tests {
	use kodecs_rtmp::sessions::{ClientSession, ClientSessionConfig, ServerSession, ServerSessionConfig};
	use kodecs_rtmp::time::RtmpTimestamp;

	/// kodecs-rtmp's sessions read the same kio as the gateway (the root `[patch]` keeps one), so the
	/// simulated clock drives the timestamps they originate.
	#[kio::test]
	async fn sessions_stamp_kio_time() {
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(12_345)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));
		// RTMP timestamps wrap every 2^32 milliseconds, and a wall clock step (an NTP correction)
		// leaves them alone.
		kio::clock::sleep(std::time::Duration::from_millis(1 << 32)).await;
		kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH);
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));

		let (mut session, _) = ClientSession::new(ClientSessionConfig::new()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(1_000)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(1_000));
	}
}

//! QMux (draft-ietf-quic-qmux) over reliable transports.
//!
//! Runs QUIC streams, datagrams, and flow control over TCP, TLS, WebSocket, and Unix
//! sockets. Speaks draft-02 by default, negotiating down to draft-01 or draft-00. The
//! streams are QUIC's: [`kuic`]'s state machine drives them, with each record handed to
//! the transport counting as acknowledged.
//!
//! # Layout
//!
//! The crate root holds the transport-independent session API: [`Session`] and its
//! [`SendStream`] / [`RecvStream`] halves, which implement
//! [`kixel_net::transport::poll`], the [`Driver`] that runs a session over the transport it
//! owns, plus the [`Config`], [`Version`], and [`Error`] types they share.
//!
//! Every constructor returns a `(Session, Driver)` pair. The driver is one future that reads
//! and writes the transport and runs the session's timers; spawn it on whatever executor
//! owns the socket. qmux spawns nothing itself and needs no tokio runtime.
//!
//! Disable the default `native` feature to supply your own transport and clock.
//! Implement [`transport::Transport`] and pass it to [`Session::connect`] or [`Session::accept`].
#![cfg_attr(
	feature = "native",
	doc = r#"
The default `native` feature includes these transports:

| Module | Entry point |
| --- | --- |
| [`tcp`] | [`tcp::connect`], [`tcp::accept`] |
| `unix` (Unix only) | `unix::connect`, `unix::accept` |
| [`tls`] | [`tls::Client`], [`tls::Server`] |
| [`ws`] | [`ws::Client`], [`ws::Server`], [`ws::Upgraded`] |

For other byte streams, wrap an [`AsyncRead`](tokio::io::AsyncRead) +
[`AsyncWrite`](tokio::io::AsyncWrite) in [`transport::Stream`].
"#
)]

// ALPN/subprotocol negotiation is only used by the TLS and WebSocket transports.
#[cfg(feature = "native")]
mod alpn;
mod config;
mod driver;
mod error;
#[cfg(feature = "native")]
mod pacing;
#[cfg(feature = "native")]
mod protocol;
mod session;
mod socket;

/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(all(test, feature = "native"), feature = "_fuzz"))]
pub mod fuzz;

/// The transport abstraction, and the byte-stream implementation.
pub mod transport;

/// Plain TCP transport.
#[cfg(feature = "native")]
pub mod tcp;

/// Unix domain socket transport.
#[cfg(all(unix, feature = "native"))]
pub mod unix;

/// TLS over TCP transport.
#[cfg(feature = "native")]
pub mod tls;

/// WebSocket transport.
#[cfg(feature = "native")]
pub mod ws;

pub use config::{Config, Protocol};
pub use driver::Driver;
pub use error::Error;
pub use error::WebSocketError;
pub use kuic::connection::mux::Version;
pub use kuic::{Limits, LimitsError};
/// Live byte-stream limits shared with the session driver.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Pacer {
	/// Limit on bytes arriving from the peer, including framing.
	pub receive: kixel_net::bandwidth::Limit,
	/// Limit on bytes sent to the peer, including framing.
	pub send: kixel_net::bandwidth::Limit,
}
pub use session::{RecvStream, SendGroup, SendStream, Session};
pub use socket::{SharedSocketStats, SocketBytes, SocketStats};

/// The largest frame draft-00 accepts, header included
#[cfg(feature = "native")]
const MAX_FRAME_SIZE: usize = 16384;

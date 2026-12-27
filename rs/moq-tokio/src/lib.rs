//! Tokio-based connection helpers for native MoQ applications.
//!
//! Establishes MoQ connections over:
//! - WebTransport (HTTP/3)
//! - Raw QUIC (with ALPN negotiation)
//! - WebSocket (qmux over WebSocket, the fallback when QUIC is blocked)
//! - TCP via the `tcp://` (plaintext) and `tls://` schemes (qmux)
//! - Unix domain socket via the `unix://` scheme (qmux, peer-credential aware; unix-only)
//!
//! Every transport is compiled in, and the URL scheme or config picks one at runtime.
//! `moq-tokio` enables `moq-net/async` unconditionally and has no `async` feature of its own.
//! [`client::Client`] connects to relays, [`server::Server`] accepts connections, and
//! [`mdns`] finds peers on the local network.
//!
//! ## Connect to a local server
//!
//! This loopback example accepts one client. In a service, check each request's grants
//! and spawn a task per admitted peer so the listener can accept the next one.
//!
//! ```
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> anyhow::Result<()> {
//! # kio::clock::host_time();
//! let socket = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse()?).await?;
//! let url = url::Url::parse(&format!("ws://{}", socket.local_addr()?))?;
//! let mut config = moq_tokio::server::Config::default();
//! config.websocket = Some(socket);
//! let mut listener = config.init_streams()?.listen().await?;
//! let server = async {
//!     for _ in 0..1 {
//!         let session = listener.accept().await?.ok().await?;
//!         session.closed().await; // Dropping the last handle would disconnect the peer.
//!     }
//!     Ok::<(), moq_tokio::Error>(())
//! };
//! let client = async {
//!     let client = moq_tokio::connect::Config::default().init(Default::default())?;
//!     let connection = client.connect(url).await?;
//!     connection.close().await?;
//!     client.close().await;
//!     Ok::<(), moq_tokio::Error>(())
//! };
//! tokio::try_join!(server, client)?;
//! # Ok(())
//! # }
//! ```
//!
//! Each listener and dialer can override the process-default rustls provider. See
//! [`crypto`]. rind checks CPU support during TLS setup and returns an error naming a missing CPU
//! feature. Older x86_64 CPUs and aarch64 boards without crypto extensions use rind's software
//! paths; aarch64 requires NEON. Armv7 is supported.

#![warn(missing_docs)]
#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

mod abort;
pub mod accept;
pub use kuic_sock::bind;
pub mod cli;
pub mod client;
pub mod connect;
pub mod connection;
pub mod crypto;
mod error;
pub mod failover;
#[cfg(all(feature = "jemalloc", unix))]
pub mod jemalloc;
#[cfg(feature = "_kixel")]
pub mod link;
pub mod listen;
mod log;
pub mod mdns;
pub mod origin;
pub mod panic;
pub mod quic;
mod resolve;
mod runtime;
pub mod secret;
pub mod server;
#[cfg(feature = "test-support")]
pub mod sim;
#[cfg(not(feature = "_relay"))]
mod source;
#[cfg(feature = "_relay")]
pub mod source;
pub mod tcp;
pub mod tls;
pub mod transport;
#[cfg(unix)]
pub mod unix;
pub mod worker;
// Resolving a `host:port` bind string is a QUIC-listener concern; the stream
// listeners take a `SocketAddr`/path straight from their config.
mod util;
#[cfg(feature = "watch")]
pub mod watch;
pub mod websocket;

/// Session settings for every qmux transport moq-tokio establishes (WebSocket, `tcp://`, `tls://`, `unix://`),
/// with `quic`'s windows, stream count, PING interval, and idle timeout (30s when unset; see
/// [`quic::Config::idle_timeout`]).
///
/// A qmux session leases receive credit as QUIC does, so it takes the same per-session
/// numbers rather than qmux's own defaults. moq-lite holds a stream open per subscription,
/// past qmux's default of 100, where a peer's opens would wait on credit forever.
fn qmux_config(quic: &quic::Resolved) -> qmux::Config {
	let mut config = qmux::Config::default();
	config.limits = quic.limits();
	config.idle_timeout = quic.qmux_idle_timeout;
	// With the idle timeout off (and no PING interval) a quiet session sends nothing, so a server that sleeps between
	// messages stays asleep: no RTT probe either.
	if config.idle_timeout.is_none() {
		config.rtt_interval = None;
	}
	config
}

/// [`qmux_config`] at the `[quic]` defaults, for a server's qmux sessions, which widen once
/// admitted (see [`server::Request::with_quic_limits`]).
fn qmux_default() -> qmux::Config {
	qmux_config(&quic::Resolved::default())
}

/// Run a qmux session's driver on the runtime, handing back the session.
fn spawn_qmux<T: qmux::transport::Transport + Send + 'static>(
	(session, driver): (qmux::Session, qmux::Driver<T>),
) -> qmux::Session {
	runtime::Spawner::current().spawn(driver);
	session
}

// Enumerated rather than globbed, so the root surface is a deliberate list and a
// new `pub` item in these modules doesn't silently join it.
pub use client::Client;
pub use connect::{Addrs, ConnectError};
pub use connection::{Backoff, Connecting, Connection, Hold, Redirect, Restart};
pub use error::{Error, Result};
pub use log::{Log, LogFormat, LogHandle, RedactedUrl};
pub use moq_net::{extract_jwt, redact_url};
pub use server::{Listener, Server};
pub use transport::Transport;

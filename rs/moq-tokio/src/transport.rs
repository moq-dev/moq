//! The network transport carrying a MoQ session.

/// The application protocols a link offers, ahead of every MoQ version. None without `_kixel`.
#[cfg(feature = "_kixel")]
pub(crate) const LINKS: &[&str] = &[kixel_net::ALPN];
#[cfg(not(feature = "_kixel"))]
pub(crate) const LINKS: &[&str] = &[];

/// A session that whichever protocol it negotiated can run over.
#[cfg(feature = "_kixel")]
pub(crate) trait Carries: moq_net::transport::poll::Boxable + Into<crate::link::Session> {}
#[cfg(feature = "_kixel")]
impl<S: moq_net::transport::poll::Boxable + Into<crate::link::Session>> Carries for S {}
#[cfg(not(feature = "_kixel"))]
pub(crate) trait Carries: moq_net::transport::poll::Boxable {}
#[cfg(not(feature = "_kixel"))]
impl<S: moq_net::transport::poll::Boxable> Carries for S {}

/// The network transport carrying a MoQ session, on either side of it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Transport {
	/// Raw QUIC, negotiating a MoQ ALPN directly.
	Quic,
	/// A WebSocket connection using qmux framing.
	WebSocket,
	/// A plaintext TCP connection using qmux framing.
	Tcp,
	/// A Unix domain socket using qmux framing.
	Unix,
	/// WebTransport over HTTP/3 on QUIC.
	WebTransport,
	/// A TCP connection using qmux framing inside TLS, a `tls://` stream link.
	Tls,
}

impl Transport {
	/// Returns the stable lowercase name used in logs and external metadata.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Quic => "quic",
			Self::WebSocket => "websocket",
			Self::Tcp => "tcp",
			Self::Unix => "unix",
			Self::WebTransport => "webtransport",
			Self::Tls => "tls",
		}
	}
}

impl std::fmt::Display for Transport {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

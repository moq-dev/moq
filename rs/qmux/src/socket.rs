//! Statistics read from the connection underneath QMux.
//!
//! QMux runs over a reliable byte stream and has no congestion controller of its
//! own, but the transport it sits on usually does. Where that transport is TCP the
//! kernel already tracks a smoothed RTT and (on Linux) a delivery-rate estimate,
//! so the figures are available immediately and cost no extra traffic. This is
//! strictly better than QMux's own [`QX_PING`](crate::Config::rtt_interval)
//! measurement, which needs a round trip before it can report anything. On Linux the kernel
//! also counts the bytes the connection carried, which a session publishes as its wire counters.

use std::sync::Arc;
use std::time::Duration;

/// Live statistics for the connection underneath a QMux session.
///
/// Implementations read through to the socket on each call rather than caching, so
/// a caller polling this sees the transport's current view. Every metric is
/// optional: `None` means this transport doesn't track it.
pub trait SocketStats: Send + Sync + 'static {
	/// Smoothed round-trip time, if the transport tracks one.
	fn rtt(&self) -> Option<Duration> {
		None
	}

	/// Initial minimum RTT from the socket, sampled once when the session starts.
	/// Later measurements come from [`Self::rtt`] so an old kernel minimum can age out.
	fn min_rtt(&self) -> Option<Duration> {
		None
	}

	/// Estimated delivery rate in **bits per second**, if the transport tracks one.
	fn estimated_send_rate(&self) -> Option<u64> {
		None
	}

	/// Bytes the connection has carried since it opened, if the transport counts them.
	///
	/// A session checks once at startup. Returning `None` then disables byte accounting for
	/// that session. Totals never decrease. TCP counts the payload above it, including TLS
	/// records and WebSocket framing.
	fn bytes(&self) -> Option<SocketBytes> {
		None
	}

	/// Hold the transport's own unsent queue to about one congestion window, returning that
	/// bound in bytes, or `None` to leave the transport's buffering alone.
	///
	/// A session calls this when it starts and again whenever a write finds the transport
	/// full, since the window moves, and hands over at most the bound per batch. What the
	/// transport holds unsent can no longer be dropped when its stream resets or expires, so
	/// a smaller queue sheds stale media sooner; less than one window would leave the link
	/// idle while the session refills it.
	fn limit_unsent(&self) -> Option<usize> {
		None
	}

	/// Size the TCP send buffer to one burst in bytes, or restore the uncapped size.
	fn limit_send_buffer(&self, _burst: Option<usize>) -> std::io::Result<()> {
		Ok(())
	}

	/// Shut the connection down, since the session's driver ended and this handle may hold
	/// its socket open. Statistics stay readable afterward.
	fn shutdown(&self) {}
}

/// What a connection has carried, as its transport counts it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SocketBytes {
	/// Bytes sent, retransmissions included and the headers below the transport excluded.
	pub sent: u64,
	/// Bytes the transport delivered to the application. A peer's duplicate retransmission is
	/// not counted: an accepted undercount.
	pub received: u64,
}

/// A shared handle to a transport's statistics.
pub type SharedSocketStats = Arc<dyn SocketStats>;

#[cfg(feature = "native")]
mod native;
#[cfg(feature = "native")]
pub(crate) use native::TcpStats;
#[cfg(all(
	test,
	feature = "native",
	any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios")
))]
pub(crate) use native::unsent_bound;

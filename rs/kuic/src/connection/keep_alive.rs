//! When to probe a quiet peer, and when it counts as stale
//!
//! QUIC and QMux share one rule: a probe goes out once the peer has been unheard for the probe
//! interval, and the peer is stale once it has been unheard for twice that, so one probe whose
//! answer is late or lost doesn't turn it stale before the next probe can be answered. Any packet
//! or record the peer sends counts as hearing from it, so a busy connection never probes. Only
//! the idle timeout closes a quiet peer.

use crate::Duration;

/// How many probe intervals the peer may go unheard before it counts as stale
const STALE_INTERVALS: u32 = 2;

/// The smallest idle timeout a QMux connection runs with, whatever the peer advertises
///
/// QMux has no probe timeout to floor it at, as QUIC does at three of them (RFC 9000 §10.1), so
/// a peer advertising a tiny idle timeout would otherwise set our probe rate. `@moq/qmux` floors
/// at the same value. A second keeps a 1 ms peer to a few probes a second.
pub(crate) const MUX_MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the peer may go unheard before it counts as stale, probing every `interval`
pub(crate) fn stale_after(interval: Duration) -> Duration {
	interval.saturating_mul(STALE_INTERVALS)
}


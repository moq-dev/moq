//! When to probe a quiet peer, and when it counts as stale
//!
//! QUIC and QMux share one rule: a probe goes out once the peer has been unheard for the probe
//! interval (up to an eighth of it early, see [`Jitter`]), and the peer is stale once it has
//! been unheard for twice that, so one probe whose answer is late or lost doesn't turn it stale
//! before the next probe can be answered. Any packet
//! or record the peer sends counts as hearing from it, so a busy connection needs no keep-alive. Only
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

/// How much earlier than the probe interval one connection probes
///
/// A shared stall leaves every idle connection last hearing its peer at the same instant, so on
/// a common interval their probes would fire in lockstep from then on. Each connection takes its
/// own share, and only ever probes early: the gap the idle timeout relies on already carries
/// the round trip and the peer's max_ack_delay on top of the interval, whichever side probes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Jitter(u64);

impl Jitter {
	/// The finest step, as a power-of-two share of the interval
	const SHIFT: u32 = 16;
	/// The most taken off the interval, an eighth of it
	const MAX: u64 = 1 << (Self::SHIFT - 3);

	/// The share for the connection whose client chose `initial_dst_cid`
	///
	/// That CID is random and already on the wire, so hashing it spreads
	/// connections without revealing anything or drawing from the connection's generator, whose
	/// later draws pick the packet numbers it skips.
	pub(crate) fn new(initial_dst_cid: &[u8]) -> Self {
		// FNV-1a
		let hash = initial_dst_cid.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
			(hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
		});
		Self((hash >> 32) % (Self::MAX + 1))
	}

	/// QMux has no initial CID, so draw its share once from the thread RNG.
	pub(super) fn random() -> Self {
		use rand::RngExt;
		Self(crate::entropy::rng().random_range(0..=Self::MAX))
	}

	/// When to probe a peer unheard for `interval`
	///
	/// Every packet heard rearms the probe, so this stays a shift and a multiply. An interval past
	/// `u64` nanoseconds, some 584 years, is capped there, which never fires either.
	#[inline]
	pub(crate) fn probe_after(self, interval: Duration) -> Duration {
		let nanos = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
		Duration::from_nanos(self.probe_nanos(nanos))
	}

	#[inline]
	fn probe_nanos(self, nanos: u64) -> u64 {
		nanos - (nanos >> Self::SHIFT) * self.0
	}
}

#[cfg(kani)]
mod proofs;

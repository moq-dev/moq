//! What a vendored controller reports, since its connection hides it behind `dyn Controller`

use std::sync::atomic::AtomicU64;

/// A controller's latest bandwidth estimate and its ProbeRTT entries so far
#[derive(Debug, Default)]
pub struct Observed {
	/// Bytes per second
	pub bandwidth: AtomicU64,
	pub probe_rtt_entries: AtomicU64,
}

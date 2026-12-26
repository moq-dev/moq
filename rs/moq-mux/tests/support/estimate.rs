//! Helpers shared by the `estimate` tests here and the private ones in `src/estimate/test.rs`.

use kio::clock::Instant;
use std::time::Duration;

pub(crate) fn at(ms: u64) -> Instant {
	Instant::ZERO.saturating_add(Duration::from_millis(ms))
}

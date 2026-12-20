//! Per-connection payload caps under a live [`Limit`].
//!
//! An ingest counts the MPEG-TS the socket yields and closes past the cap plus its burst, since
//! SRT has no receiver backpressure.

use std::time::Duration;

use kio::clock::Instant;
use moq_net::bandwidth::{Cap, Limit, Rate};

/// The largest payload one SRT data packet carries at our 1500-byte MSS.
const MAX_PAYLOAD: u64 = 1456;

/// `cap`'s burst, or long enough at its rate for one full packet, whichever is longer: a
/// smaller burst would close a publisher on its first full packet, however far under the cap.
/// The floor covers one data packet only: a message SRT reassembles from several still has to
/// fit the burst.
fn burst(cap: Cap) -> Duration {
	let bps = u128::from(cap.rate.as_bps().max(1));
	let packet = (u128::from(MAX_PAYLOAD) * 8 * 1_000_000_000).div_ceil(bps);
	cap.burst
		.max(Duration::from_nanos(u64::try_from(packet).unwrap_or(u64::MAX)))
}

/// One connection's credit under its current cap, with a bucket of its own even when several
/// connections share a [`Limit`]. The caller follows the limit and [`set`](Self::set)s each
/// change as it happens, so credit earned while idle accrues at the cap in force.
pub(crate) struct Meter(Option<(Cap, kongest::Pacer)>);

impl Meter {
	/// A meter at `cap`, or uncapped for `None`, starting with a full burst.
	pub fn new(cap: Option<Cap>, now: Instant) -> Self {
		Self(cap.map(|cap| (cap, kongest::Pacer::new(cap.rate.as_bps(), burst(cap), now))))
	}

	/// Change the cap at `now`, keeping earned credit up to a new burst.
	pub fn set(&mut self, cap: Option<Cap>, now: Instant) {
		match (&mut self.0, cap) {
			(Some((old, pacer)), Some(cap)) => {
				pacer.set(cap.rate.as_bps(), burst(cap), now);
				*old = cap;
			}
			(_, cap) => *self = Self::new(cap, now),
		}
	}

	/// Spend `bytes` the peer sent, or fail with the cap's rate once they run past the cap plus
	/// its burst.
	pub fn charge(&mut self, bytes: u64, now: Instant) -> Result<(), Rate> {
		let Some((cap, pacer)) = &mut self.0 else {
			return Ok(());
		};
		match pacer.take(bytes, now) {
			true => Ok(()),
			false => Err(cap.rate),
		}
	}
}

/// The next cap `limit` changes to, or never without a limit.
pub(crate) async fn changed(limit: &mut Option<Limit>) -> Option<Cap> {
	match limit {
		Some(limit) => limit.changed().await,
		None => std::future::pending().await,
	}
}

#[cfg(test)]
mod test;

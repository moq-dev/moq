//! Per-connection payload caps under a live [`Limit`].
//!
//! An ingest counts the MPEG-TS the socket yields and closes past the cap plus its burst, since
//! SRT has no receiver backpressure. An egress ([`Egress`]) counts the media it sends, repairs
//! included, against one [`Credit`]: it paces what it admitted and skips what it can't afford.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kio::clock::Instant;
use moq_net::bandwidth::{Cap, Limit, Rate};

mod egress;

pub(crate) use egress::Egress;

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

	fn cap(&self) -> Option<Cap> {
		self.0.as_ref().map(|(cap, _)| *cap)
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

/// The credit an egress's media and the retransmissions of it share, uncapped until
/// [`cap`](Self::cap)ped. The egress charges each payload as it hands it to the connection, whose
/// task charges each repair.
#[derive(Clone, Default)]
pub(crate) struct Credit(Arc<Mutex<Shared>>);

struct Shared {
	limit: Option<Limit>,
	meter: Meter,
	/// What the payload waiting to go out next costs, which repairs leave for it.
	waiting: u64,
}

impl Default for Shared {
	fn default() -> Self {
		Self {
			limit: None,
			meter: Meter(None),
			waiting: 0,
		}
	}
}

impl Credit {
	/// Follow `limit` from `now` on, starting with a full burst.
	pub fn cap(&self, mut limit: Limit, now: Instant) {
		let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		shared.meter = Meter::new(limit.get(), now);
		shared.limit = Some(limit);
	}

	/// The state under the cap in force at `now`.
	fn shared(&self, now: Instant) -> MutexGuard<'_, Shared> {
		// Every update leaves the state whole, so one a panic interrupted is still usable.
		let mut shared = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let shared_mut = &mut *shared;
		if let Some(limit) = &mut shared_mut.limit {
			let cap = limit.get();
			if cap != shared_mut.meter.cap() {
				shared_mut.meter.set(cap, now);
			}
		}
		shared
	}

	/// Note a change of the cap at `now`, so credit earned while idle accrues at the one in force.
	fn follow(&self, now: Instant) {
		drop(self.shared(now));
	}

	/// The limit followed, if any, to wait on its changes.
	fn limit(&self) -> Option<Limit> {
		self.shared(Instant::now()).limit.clone()
	}

	/// Whether `bytes` of media could go out now. Nothing could under a zero cap.
	fn affords(&self, bytes: u64, now: Instant) -> bool {
		match &mut self.shared(now).meter.0 {
			Some((_, pacer)) => pacer.available(now) >= bytes.max(1),
			None => true,
		}
	}

	/// The most credit an idle connection holds, or `None` while uncapped.
	fn burst(&self, now: Instant) -> Option<u64> {
		self.shared(now).meter.0.as_ref().map(|(_, pacer)| pacer.capacity())
	}

	/// Spend `bytes`, at most [`MAX_PAYLOAD`], on the next payload out, or fail with when to try
	/// again: `None` until the cap changes. Repairs leave it the credit it waits for.
	fn spend(&self, bytes: u64, now: Instant) -> std::result::Result<(), Option<Instant>> {
		debug_assert!(bytes <= MAX_PAYLOAD);
		let mut shared = self.shared(now);
		shared.waiting = 0;
		let Some((_, pacer)) = &mut shared.meter.0 else {
			return Ok(());
		};
		if pacer.take(bytes, now) {
			return Ok(());
		}
		let at = pacer.ready_at(bytes, now);
		shared.waiting = bytes;
		Err(at)
	}

	/// Let `send` retransmit up to the bytes given, which leave enough for the payload waiting to go
	/// out, and spend the bytes it says it did.
	pub fn repair(&self, now: Instant, send: impl FnOnce(u64) -> u64) {
		// Held across `send`, so the egress can't spend the same credit meanwhile.
		let mut shared = self.shared(now);
		let waiting = shared.waiting;
		let Some((_, pacer)) = &mut shared.meter.0 else {
			send(u64::MAX);
			return;
		};
		let repaired = send(pacer.available(now).saturating_sub(waiting));
		let spent = pacer.take(repaired, now);
		debug_assert!(spent, "retransmitted {repaired} bytes past the budget");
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

use crate::Instant;
use std::time::Duration;

/// A token bucket for packet payloads, initially full and refilled at a fixed bit rate.
///
/// Use [`take`](Self::take) for traffic that can be dropped and [`ready_at`](Self::ready_at)
/// to wait for a packet that must be delivered. Both draw from the same burst.
#[derive(Debug, Clone)]
pub struct Pacer {
    bps: u64,
    burst: u64,
    reserved: Option<Reservation>,
    suspended: Option<Reservation>,
    prev: Instant,
    // Keep fractions of a byte across frequent polls, even below eight bits/s.
    credit: u128,
}

// Credit beyond the burst belongs exclusively to the queued packet. Smaller
// packets can still use normal credit without releasing or spending the excess.
#[derive(Debug, Clone)]
struct Reservation {
    bytes: u64,
    extra: u128,
}

const BYTE: u128 = 8_000_000_000; // bit-nanoseconds

fn capacity(bps: u64, burst: Duration) -> u64 {
    u64::try_from(u128::from(bps).saturating_mul(burst.as_nanos()) / BYTE).unwrap_or(u64::MAX)
}

impl Pacer {
    /// Start with `burst` worth of whole bytes at `bits_per_second`.
    pub fn new(bits_per_second: u64, burst: Duration, now: Instant) -> Self {
        let burst = capacity(bits_per_second, burst);
        Self {
            bps: bits_per_second,
            burst,
            reserved: None,
            suspended: None,
            prev: now,
            credit: u128::from(burst) * BYTE,
        }
    }

    /// Change the rate and burst, retaining earned credit up to the new burst.
    pub fn set(&mut self, bits_per_second: u64, burst: Duration, now: Instant) {
        self.refill(now);
        self.bps = bits_per_second;
        self.burst = capacity(bits_per_second, burst);
        self.credit = self.credit.min(u128::from(self.burst) * BYTE);
        self.suspended = None;
        self.cancel_wait();
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.prev);
        self.prev = self.prev.max(now);
        let earned = u128::from(self.bps) * elapsed.as_nanos();
        let refill = earned.min(u128::from(self.burst) * BYTE - self.credit);
        self.credit += refill;
        if let Some(wait) = &mut self.reserved {
            let limit = u128::from(wait.bytes - self.burst) * BYTE;
            wait.extra += (earned - refill).min(limit - wait.extra);
        }
    }

    /// Whole bytes available now, capped at the configured burst.
    pub fn available(&mut self, now: Instant) -> u64 {
        self.refill(now);
        (self.credit / BYTE) as u64
    }

    /// Maximum credit that can accumulate while idle, in bytes.
    pub fn capacity(&self) -> u64 {
        self.burst
    }

    /// Temporarily give another packet priority without spending the queued packet's excess.
    ///
    /// One reservation can be suspended. Call [`cancel_wait`](Self::cancel_wait) after
    /// sending or abandoning the priority traffic to resume the original packet.
    pub fn preempt(&mut self, now: Instant) {
        self.refill(now);
        if self.suspended.is_none() {
            self.suspended = self.reserved.take();
        }
    }

    /// Discard the current wait and resume any suspended reservation.
    pub fn cancel_wait(&mut self) {
        self.reserved = self.suspended.take();
    }

    /// Spend a packet's payload if there is enough credit, leaving it untouched otherwise.
    /// Only the size reserved by [`ready_at`](Self::ready_at) can exceed the burst.
    pub fn take(&mut self, bytes: u64, now: Instant) -> bool {
        self.refill(now);
        let cost = u128::from(bytes) * BYTE;
        if bytes <= self.burst {
            let Some(left) = self.credit.checked_sub(cost) else {
                return false;
            };
            self.credit = left;
        } else {
            let Some(wait) = &self.reserved else {
                return false;
            };
            if wait.bytes != bytes || self.credit + wait.extra < cost {
                return false;
            }
            self.credit = 0;
            self.reserved = None;
        }
        true
    }

    /// Earliest send time for the head packet, or `None` when paused or beyond clock range.
    ///
    /// A packet larger than the burst starts earning the excess only once queued.
    /// Recheck after rate changes. A different size replaces the reservation.
    /// Call [`cancel_wait`](Self::cancel_wait) if the packet is abandoned.
    pub fn ready_at(&mut self, bytes: u64, now: Instant) -> Option<Instant> {
        self.refill(now);
        if self
            .reserved
            .as_ref()
            .is_some_and(|wait| wait.bytes != bytes)
        {
            self.reserved = None;
        }
        let extra = self.reserved.as_ref().map_or(0, |wait| wait.extra);
        let missing = (u128::from(bytes) * BYTE).saturating_sub(self.credit + extra);
        if missing == 0 {
            return Some(now);
        }
        if self.bps == 0 {
            return None;
        }
        let nanos = missing.div_ceil(u128::from(self.bps));
        let at = now.checked_add(Duration::from_nanos(u64::try_from(nanos).ok()?))?;
        if bytes > self.burst {
            self.reserved = Some(Reservation { bytes, extra });
        }
        Some(at)
    }
}

#[cfg(test)]
mod test;

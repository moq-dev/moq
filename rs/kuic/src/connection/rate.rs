//! The token bucket that holds a connection to a [`Rate`](crate::Rate) cap in one direction.

use std::num::NonZeroU64;
use std::time::Duration;

use crate::Instant;

/// How long a cap's rate may be spent at once, after the bucket sat full.
const BURST: Duration = Duration::from_secs(1);

const NANOS_PER_SEC: u128 = 1_000_000_000;
/// Units of [`Bucket::credit`] in a byte, which a rate in bytes per second earns each nanosecond.
const CREDIT_PER_BYTE: i128 = NANOS_PER_SEC as i128;

/// Bytes accrue at `rate` up to a burst of [`BURST`] at that rate, and charges spend them.
///
/// A charge may overdraw the bucket, leaving a deficit the rate repays before anything is
/// available again, so a cap enforced by withholding credit can still account for bytes that
/// arrive on credit granted earlier.
#[derive(Debug, Clone)]
pub(crate) struct Bucket {
	/// Bytes per second.
	rate: NonZeroU64,
	burst: u64,
	/// Signed `i128` balance in billionths of a byte (`1 / CREDIT_PER_BYTE` bytes), positive up to
	/// `burst * CREDIT_PER_BYTE` and negative while a deficit is repaid, stored as two 64-bit
	/// words so `Bucket` stays 8-byte aligned and preserves `StreamsState`/`Conn` field layout.
	/// Keeping sub-byte credit lets [`Self::refill`] advance `refilled` to `now` without losing
	/// fractions of a byte, so re-polling before [`Self::ready_at`] names the same release instant.
	credit_lo: u64,
	credit_hi: i64,
	/// The instant `credit` is current to, or `None` before the first refill. The bucket starts
	/// full, and a full bucket earns nothing however long it sits, so no instant is needed yet.
	refilled: Option<Instant>,
}

impl Bucket {
	/// A full bucket.
	pub(crate) fn new(rate: NonZeroU64) -> Self {
		let burst = burst(rate);
		let credit = i128::from(burst) * CREDIT_PER_BYTE;
		Self {
			rate,
			burst,
			credit_lo: credit as u64,
			credit_hi: (credit >> 64) as i64,
			refilled: None,
		}
	}

	fn credit(&self) -> i128 {
		i128::from(self.credit_lo) | (i128::from(self.credit_hi) << 64)
	}

	fn set_credit(&mut self, value: i128) {
		self.credit_lo = value as u64;
		self.credit_hi = (value >> 64) as i64;
	}

	/// Change the rate, keeping what was earned up to the new, possibly smaller, burst.
	///
	/// Time since the last refill accrues at the new rate.
	pub(crate) fn set_rate(&mut self, rate: NonZeroU64) {
		self.rate = rate;
		self.burst = burst(rate);
		let clamped = self.credit().min(self.full());
		self.set_credit(clamped);
	}

	/// Bytes per second.
	pub(crate) fn rate(&self) -> u64 {
		self.rate.get()
	}

	/// The most the bucket holds.
	pub(crate) fn burst(&self) -> u64 {
		self.burst
	}

	fn full(&self) -> i128 {
		i128::from(self.burst) * CREDIT_PER_BYTE
	}

	/// Earn what accrued up to `now`.
	///
	/// Call it before every [`Self::charge`], so time the bucket sat full is not credited after
	/// the charge.
	pub(crate) fn refill(&mut self, now: Instant) {
		let full = self.full();
		let credit = self.credit();
		let Some(prev) = self.refilled.filter(|_| credit < full) else {
			self.refilled = Some(self.refilled.map_or(now, |prev| prev.max(now)));
			return;
		};
		let elapsed = now.saturating_duration_since(prev).as_nanos();
		let gained = i128::try_from(u128::from(self.rate.get()).saturating_mul(elapsed)).unwrap_or(i128::MAX);
		self.set_credit(credit.saturating_add(gained).min(full));
		self.refilled = Some(prev.max(now));
	}

	/// Spend `bytes`, possibly past what is available.
	pub(crate) fn charge(&mut self, bytes: u64) {
		let next = self.credit().saturating_sub(i128::from(bytes) * CREDIT_PER_BYTE);
		self.set_credit(next);
	}

	/// The bytes available as of the last refill: none while a deficit is repaid.
	pub(crate) fn available(&self) -> u64 {
		let credit = self.credit();
		if credit <= 0 {
			0
		} else {
			u64::try_from(credit / CREDIT_PER_BYTE).unwrap_or(u64::MAX)
		}
	}

	/// When [`Self::available`] reaches `want`, at most the burst, or `None` if it already has.
	pub(crate) fn ready_at(&self, want: u64) -> Option<Instant> {
		debug_assert!(want <= self.burst, "{want} bytes never fit a {} byte burst", self.burst);
		let want = i128::from(want) * CREDIT_PER_BYTE;
		let credit = self.credit();
		if credit >= want {
			return None;
		}
		// Not refilled yet means full, which holds every `want` up to the burst.
		let refilled = self.refilled?;
		// Positive shortfall in billionths of a byte; `credit < want`, so `abs_diff` is exact.
		let short = want.abs_diff(credit);
		// Round up, so the wait always earns the whole shortfall.
		Some(refilled.saturating_add(nanos(short.div_ceil(u128::from(self.rate.get())))))
	}

	/// When `bytes` may be sent at `now`: `None` for now, or the instant to ask again.
	///
	/// A send larger than the burst waits for a full bucket rather than forever.
	pub(crate) fn delay(&mut self, now: Instant, bytes: u64) -> Option<Instant> {
		self.refill(now);
		self.ready_at(bytes.min(self.burst))
	}
}

fn burst(rate: NonZeroU64) -> u64 {
	u64::try_from(u128::from(rate.get()) * BURST.as_nanos() / NANOS_PER_SEC)
		.unwrap_or(u64::MAX)
		.max(1)
}

fn nanos(nanos: u128) -> Duration {
	Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rate(bytes: u64) -> NonZeroU64 {
		NonZeroU64::new(bytes).unwrap()
	}

	#[test]
	fn starts_full_and_refills_at_the_rate() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(1000));
		assert_eq!(bucket.available(), 1000);
		bucket.refill(start);
		bucket.charge(1000);
		assert_eq!(bucket.available(), 0);
		assert_eq!(
			bucket.ready_at(250),
			Some(start.saturating_add(Duration::from_millis(250)))
		);

		bucket.refill(start.saturating_add(Duration::from_millis(250)));
		assert_eq!(bucket.available(), 250);
		assert_eq!(bucket.ready_at(250), None);
	}

	#[test]
	fn idle_time_never_banks_more_than_the_burst() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(1000));
		bucket.refill(start);
		bucket.refill(start.saturating_add(Duration::from_secs(60)));
		assert_eq!(bucket.available(), 1000);
		bucket.charge(1000);
		bucket.refill(start.saturating_add(Duration::from_secs(60)));
		assert_eq!(bucket.available(), 0, "time spent full earns nothing after the charge");
	}

	#[test]
	fn a_deficit_is_repaid_before_anything_is_available() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(1000));
		bucket.refill(start);
		bucket.charge(1500);
		assert_eq!(bucket.available(), 0);
		assert_eq!(
			bucket.ready_at(1),
			Some(start.saturating_add(Duration::from_millis(501)))
		);
		bucket.refill(start.saturating_add(Duration::from_millis(500)));
		assert_eq!(bucket.available(), 0);
		bucket.refill(start.saturating_add(Duration::from_millis(600)));
		assert_eq!(bucket.available(), 100);
	}

	#[test]
	fn fractions_of_a_byte_carry_over() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(3));
		bucket.refill(start);
		bucket.charge(3);
		for ms in (100..=1000).step_by(100) {
			bucket.refill(start.saturating_add(Duration::from_millis(ms)));
		}
		assert_eq!(bucket.available(), 3);
	}

	#[test]
	fn lowering_the_rate_drops_what_the_new_burst_cannot_hold() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(1000));
		bucket.refill(start);
		bucket.set_rate(rate(100));
		assert_eq!(bucket.burst(), 100);
		assert_eq!(bucket.available(), 100);
	}

	#[test]
	fn a_send_larger_than_the_burst_waits_for_a_full_bucket() {
		let start = Instant::now();
		let mut bucket = Bucket::new(rate(1000));
		assert_eq!(bucket.delay(start, 5000), None);
		bucket.charge(5000);
		let ready = bucket.delay(start, 5000).unwrap();
		assert_eq!(ready, start.saturating_add(Duration::from_secs(5)));
		assert_eq!(bucket.delay(ready, 5000), None);
	}

	/// Asking again before the instant `delay` named, with nothing charged, always names the same
	/// release instant, even when earned and remaining byte fractions sum past a nanosecond.
	#[test]
	fn delay_keeps_its_release() {
		let start = Instant::now();
		for (bps, charge, want, step_ns) in [
			// 3/7 + 2/7 = 5/7: floor(3e9/7) + ceil(2e9/7) < ceil(5e9/7) by 1 ns.
			(7, 7, 5, 50_000_000),
			// Deficit case: floor(2e9/3) + ceil(2e9/3) < ceil(4e9/3) by 1 ns.
			(3, 6, 1, 100_000_000),
			// Realistic send cap with non-dividing rate polled on sub-microsecond ticks.
			(625_003, 625_003, 1200, 700),
		] {
			let mut bucket = Bucket::new(rate(bps));
			bucket.refill(start);
			bucket.charge(charge);
			let release = bucket.delay(start, want).expect("short bucket waits");
			let mut now = start;
			while now < release {
				assert_eq!(
					bucket.delay(now, want),
					Some(release),
					"rate={bps} charge={charge} want={want} at {now:?}"
				);
				now = now.saturating_add(Duration::from_nanos(step_ns));
			}
			assert_eq!(bucket.delay(release, want), None);
		}
	}
}

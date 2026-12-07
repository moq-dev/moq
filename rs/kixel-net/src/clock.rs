//! Caller-supplied time for protocol and model drivers.
//!
//! Drivers take the current [`Instant`] on every poll and never read a clock.

pub use kio::clock::{Deadline, Deadlines, Instant};

/// The protocol epoch, 2020-01-01T00:00:00Z: wall times on the wire count from it.
///
/// Counting from 50 years after the Unix epoch keeps a millisecond count about 1.5e12
/// smaller, trimming a byte or two off its varint.
pub const EPOCH: kio::clock::Wall = kio::clock::Wall::from_unix_secs(1_577_836_800);

/// A state machine polled with caller-supplied time.
///
/// Each poll advances the driver to `now`, processes ready work, and registers
/// `waiter` for external activity. `Ok(Some(at))` asks to be polled again by
/// `at` (or sooner, on a wake); `Ok(None)` means only external activity can
/// make progress. `Err` is terminal: the driver has finished and must not be
/// polled again.
pub trait Driver {
	/// Terminal result returned once the driver finishes.
	type Error;

	/// Advance to `now` and process ready work.
	fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Self::Error>;
}

/// Run a driver to completion on the ambient runtime, sleeping until each deadline.
#[cfg(feature = "async")]
pub fn run<D: Driver>(driver: D) -> impl Future<Output = D::Error> {
	let mut driver = Box::new(driver);
	kio::clock::drive(move |now, waiter| driver.poll(now, waiter))
}

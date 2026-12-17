//! The entropy behind keys, connection IDs, and seeds that no configuration supplies
//!
//! Secret keys come from the crypto provider's random source; the rest from kio's ambient
//! generator, which is the thread's outside a simulation and the simulator's seeded one inside
//! `kio::clock::sim::run`, so a simulated run's seed replays connection IDs and PING jitter too.
//!
//! Tests replace it with a per-thread seeded generator, so one seed reproduces a whole run.

#[cfg(not(test))]
pub(crate) fn rng() -> kio::clock::Rng {
	kio::clock::rng()
}

/// A generator seeded straight from the OS, not the thread rng, so forked processes diverge
///
/// Panics if the OS random source fails.
#[cfg(not(test))]
pub(crate) fn std_rng() -> rand::rngs::StdRng {
	use rand::SeedableRng;
	rand::rngs::StdRng::try_from_rng(&mut rand::rngs::SysRng)
		.expect("failed to seed random number generator from system")
}

/// Fill `out` with key material from `provider`'s random source
///
/// Panics if the provider's random source fails, as the OS one would.
#[cfg(not(test))]
pub(crate) fn secret(provider: &rustls::crypto::CryptoProvider, out: &mut [u8]) {
	provider
		.secure_random
		.fill(out)
		.expect("the crypto provider failed to generate random bytes");
}

#[cfg(test)]
pub(crate) use seeded::{reseed, rng, secret, std_rng};

#[cfg(test)]
mod seeded {
	use std::{cell::RefCell, convert::Infallible};

	use rand::{Rng, SeedableRng, TryCryptoRng, TryRng, rngs::StdRng};

	thread_local! {
		// Every test thread starts from the same state, so a test that never reseeds still
		// replays identically.
		static RNG: RefCell<StdRng> = RefCell::new(StdRng::seed_from_u64(0));
	}

	/// Restarts this thread's entropy from `seed`
	pub(crate) fn reseed(seed: u64) {
		RNG.with_borrow_mut(|rng| *rng = StdRng::seed_from_u64(seed));
	}

	pub(crate) fn rng() -> Thread {
		Thread
	}

	pub(crate) fn std_rng() -> StdRng {
		StdRng::from_rng(&mut Thread)
	}

	/// Key material from this thread's seeded generator, so a seed replays keys too
	pub(crate) fn secret(_provider: &rustls::crypto::CryptoProvider, out: &mut [u8]) {
		Thread.fill_bytes(out);
	}

	/// A handle to this thread's seeded generator
	pub(crate) struct Thread;

	impl TryRng for Thread {
		type Error = Infallible;

		fn try_next_u32(&mut self) -> Result<u32, Infallible> {
			Ok(RNG.with_borrow_mut(|rng| rng.next_u32()))
		}

		fn try_next_u64(&mut self) -> Result<u64, Infallible> {
			Ok(RNG.with_borrow_mut(|rng| rng.next_u64()))
		}

		fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
			RNG.with_borrow_mut(|rng| rng.fill_bytes(dst));
			Ok(())
		}
	}

	// Stands in for the thread's CSPRNG; only tests see it.
	impl TryCryptoRng for Thread {}
}

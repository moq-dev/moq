//! The model's only reads of the local clock.
//!
//! Everything else takes time from its caller: drivers are polled with an instant,
//! and cache pools collect at the one they are handed. What reads the clock here is
//! the explicit [`Timestamp::now`](crate::Timestamp::now) convenience, the
//! [`anchor`] that maps an instant onto a timestamp, the arrival a group stamps on
//! each frame it caches, the cache's wall-clock staleness, and the [`Captured`]
//! clock a datagram track ages its datagrams on, so a port swaps this module for its
//! platform's clock.

use std::hash::{Hash, Hasher};
#[cfg(test)]
use std::sync::LazyLock;
use std::time::Duration;

/// The current instant on the model's clock.
pub(super) fn now() -> crate::clock::Instant {
	kio::clock::now()
}

/// The instant a cache judges wall-clock staleness by, before the time its drivers
/// supplied is folded in; see `cache::Pool::now_wall`.
///
/// The ambient runtime's clock where there is one, so a paused test runtime pauses
/// staleness along with the drivers it supplies time to.
#[cfg(not(test))]
pub(super) fn wall() -> crate::clock::Instant {
	kio::clock::now()
}

/// Unit tests freeze the wall clock, so only time a test supplies moves it: the
/// simulated clock inside `kio::clock::sim`, or a pool stepped by hand outside it.
#[cfg(test)]
pub(super) fn wall() -> crate::clock::Instant {
	static FROZEN: LazyLock<crate::clock::Instant> = LazyLock::new(kio::clock::now);
	match kio::clock::sim::is_running() {
		true => kio::clock::now(),
		false => *FROZEN,
	}
}

/// The clock a datagram track stamps and ages its datagrams on, captured where the track
/// was created and read live from whichever thread or runtime its handles run on.
///
/// The ambient [`now`] is the wrong clock for an age that writers and readers on different
/// workers compare: a worker inside a `kio::clock::Deadlines` queue reads the instant last
/// handed to that queue, and a paused or manual runtime reads its own timeline.
//
// A trait object, whose auto traits are declared, so proving a session's tasks `Send` doesn't
// recurse through the runtime handle a captured clock may hold.
pub(super) struct Captured(Box<dyn Fn() -> crate::clock::Instant + Send + Sync>);

impl Captured {
	/// Capture the ambient clock.
	///
	/// Unit tests capture the simulated clock inside `kio::clock::sim`, and outside it the
	/// frozen [`wall`], so the host's scheduling never ages a datagram a test didn't.
	pub(super) fn current() -> Self {
		#[cfg(test)]
		if !kio::clock::sim::is_running() {
			return Self(Box::new(wall));
		}
		let clock = kio::clock::Clock::current();
		Self(Box::new(move || clock.now()))
	}

	/// The current instant on the captured clock.
	pub(super) fn now(&self) -> crate::clock::Instant {
		(self.0)()
	}
}

/// Where [`Timestamp`](crate::Timestamp)s count from: an instant, and the
/// timestamp it maps to.
///
/// A timestamp isn't a real clock; it only needs to be non-negative and roughly
/// monotonic with wall time. A random jitter per ambient clock makes it read late,
/// which deters using it as a wall clock and catches implementations that assume
/// unrelated broadcasts are synchronized.
///
/// The jitter is derived from the ambient seed and the clock's origin rather than
/// drawn, so it stays fixed for the clock without a cache that simulated runs, which
/// all share one origin, would leak into each other.
pub(super) fn anchor() -> (crate::clock::Instant, Duration) {
	let (instant, wall) = kio::clock::origin();
	let mut hasher = std::hash::DefaultHasher::new();
	(kio::clock::seed(), instant, wall).hash(&mut hasher);
	let jitter = Duration::from_millis(1 + hasher.finish() % 69_419);
	(instant, offset(wall, jitter))
}

/// Wall time since [`EPOCH`](crate::clock::EPOCH), less the jitter.
///
/// Saturates to zero on a wall clock set before 2020 (an unsynced clock), since only a
/// non-negative start matters.
fn offset(wall: kio::clock::Wall, jitter: Duration) -> Duration {
	wall.saturating_duration_since(crate::clock::EPOCH)
		.saturating_sub(jitter)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Outside the simulator the host clock moves on its own, which must not age
	/// cached groups a test never stepped.
	#[test]
	fn unit_tests_freeze_the_cache_clock() {
		let frozen = wall();
		while kio::clock::now() <= frozen {
			std::hint::spin_loop();
		}
		assert_eq!(wall(), frozen);
	}

	#[test]
	fn each_ambient_clock_owns_its_wall_anchor() {
		let first = kio::clock::sim::run(async { anchor() });
		let second = kio::clock::sim::run(async {
			kio::clock::sim::step_wall(kio::clock::Manual::WALL_START + Duration::from_secs(86_400));
			let before = anchor();
			kio::clock::sim::step_wall(kio::clock::Manual::WALL_START - Duration::from_secs(86_400));
			assert_eq!(
				anchor(),
				before,
				"a wall correction does not retime an established anchor"
			);
			before
		});
		assert!(
			second.1 > first.1 + Duration::from_secs(60),
			"the later wall belongs to a new clock"
		);
	}
}

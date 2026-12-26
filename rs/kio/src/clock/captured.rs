//! The ambient clock, captured so it reads the same from anywhere.

use std::time::Duration;

use crate::clock::{Instant, Wall};

/// The ambient clock as it was when [`current`](Self::current) captured it.
///
/// It keeps reading that clock from any thread, runtime, or clock context, so stamps taken
/// through it share one timeline wherever they are taken. The ambient [`now`](crate::clock::now)
/// reads whichever clock the caller happens to be in, and instants from different clocks don't
/// compare. Clones read the same clock.
#[derive(Clone)]
pub struct Clock(Source);

#[derive(Clone)]
enum Source {
	/// The host clock every unpaused runtime and plain thread shares.
	Host,
	/// A [`Deadlines`](crate::clock::Deadlines) queue with a wall time of its own.
	Queue(crate::clock::Deadlines),
	/// A tokio runtime's own clock, which differs from the host's while it is paused.
	#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
	Runtime(tokio::runtime::Handle),
	/// A manual clock installed on a tokio runtime.
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	Installed(crate::clock::Installed),
	/// A simulator run, by id: only a thread inside that run can read it.
	#[cfg(feature = "sim")]
	Sim(u64),
}

impl Clock {
	/// Capture the ambient clock, in the order [`now`](crate::clock::now) picks it.
	///
	/// [`LiveDeadlines`](crate::clock::LiveDeadlines) always captures the host clock.
	/// An entered [`Deadlines`](crate::clock::Deadlines) queue with its own wall time is the
	/// capture. Any other is a view of the clock it is advanced from, so the capture is that clock:
	/// the installed or simulated one, else the host's.
	pub fn current() -> Self {
		let entered = super::deadline::entered();
		if entered.as_ref().is_some_and(|queue| queue.live()) {
			return Self(Source::Host);
		}
		if let Some(queue) = entered.as_ref().filter(|queue| queue.owns_wall()) {
			return Self(Source::Queue(queue.clone()));
		}
		let entered = entered.is_some();
		#[cfg(all(feature = "manual", not(target_family = "wasm")))]
		if entered && let Some(clock) = super::deadline::installed() {
			return Self(Source::Installed(clock));
		}
		#[cfg(feature = "sim")]
		if let Some(id) = super::sim::run_id() {
			return Self(Source::Sim(id));
		}
		if entered {
			return Self(Source::Host);
		}
		#[cfg(all(feature = "manual", not(target_family = "wasm")))]
		if let Some(clock) = super::installed::current() {
			return Self(Source::Installed(clock));
		}
		#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			return Self(Source::Runtime(runtime));
		}
		Self(Source::Host)
	}

	/// The current instant on this clock.
	///
	/// # Panics
	///
	/// When captured inside a simulator run and read outside it.
	pub fn now(&self) -> Instant {
		match &self.0 {
			Source::Host => super::runtime::host_now(),
			Source::Queue(queue) => queue.now(),
			#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
			Source::Runtime(runtime) => {
				let _entered = runtime.enter();
				super::runtime::now()
			}
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => clock.now(),
			#[cfg(feature = "sim")]
			Source::Sim(id) => super::sim::now_in(*id),
		}
	}

	/// The current wall time on this clock.
	///
	/// # Panics
	///
	/// When captured inside a simulator run and read outside it, or when the host's wall clock
	/// reads before 1970.
	pub fn wall(&self) -> Wall {
		match &self.0 {
			Source::Host => super::runtime::host_wall(),
			Source::Queue(queue) => queue.wall().expect("the queue keeps its own wall time"),
			#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
			Source::Runtime(runtime) => {
				let _entered = runtime.enter();
				super::runtime::runtime_wall()
			}
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => clock.wall(),
			#[cfg(feature = "sim")]
			Source::Sim(id) => super::sim::wall_in(*id),
		}
	}

	/// How long the host has spent suspended, which [`now`](Self::now) does not count.
	///
	/// Its growth between two reads is how long the host slept between them, so adding it to the
	/// instants' difference measures elapsed time across a suspend. Linux, Android and Apple
	/// report how long the host slept. Other platforms, and builds without the default `unsafe`
	/// feature, report zero for the host. A paused runtime also reads the host's suspend time.
	/// Two reads taken within nanoseconds of each other can differ by that much.
	///
	/// # Panics
	///
	/// When captured inside a simulator run and read outside it.
	pub fn suspended(&self) -> Duration {
		match &self.0 {
			Source::Host => super::runtime::suspended(),
			// Handed only instants, the queue never sees the host sleep.
			Source::Queue(_) => std::time::Duration::ZERO,
			#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
			Source::Runtime(_) => super::runtime::suspended(),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => clock.suspended(),
			#[cfg(feature = "sim")]
			Source::Sim(id) => super::sim::suspended_in(*id),
		}
	}
}

/// Two captures are equal when they read the same clock.
impl PartialEq for Clock {
	fn eq(&self, other: &Self) -> bool {
		match (&self.0, &other.0) {
			(Source::Host, Source::Host) => true,
			(Source::Queue(a), Source::Queue(b)) => a.same(b),
			#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
			(Source::Runtime(a), Source::Runtime(b)) => a.id() == b.id(),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			(Source::Installed(a), Source::Installed(b)) => a.same(b),
			#[cfg(feature = "sim")]
			(Source::Sim(a), Source::Sim(b)) => a == b,
			_ => false,
		}
	}
}

impl Eq for Clock {}

impl std::fmt::Debug for Clock {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match &self.0 {
			Source::Host => f.write_str("Host"),
			Source::Queue(queue) => f.debug_tuple("Queue").field(&queue.now()).finish(),
			#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
			Source::Runtime(runtime) => f.debug_tuple("Runtime").field(&runtime.id()).finish(),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => std::fmt::Debug::fmt(clock, f),
			#[cfg(feature = "sim")]
			Source::Sim(id) => f.debug_tuple("Sim").field(id).finish(),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::Clock;

	fn paused() -> tokio::runtime::Runtime {
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap()
	}

	/// A clock captured in a paused runtime keeps reading it from another runtime and a plain
	/// thread, where the ambient clock is a different one.
	#[test]
	fn a_paused_runtime_reads_the_same_everywhere() {
		let first = paused();
		let (clock, at) = first.block_on(async {
			tokio::time::advance(Duration::from_secs(60)).await;
			let clock = Clock::current();
			(clock.clone(), clock.now())
		});
		assert_eq!(clock.now(), at, "the paused clock did not move");

		let second = paused();
		second.block_on(async {
			tokio::time::advance(Duration::from_secs(3600)).await;
			assert_eq!(clock.now(), at, "another runtime's time is not this clock's");
			assert_ne!(Clock::current(), clock);
		});
		std::thread::scope(|scope| {
			scope.spawn(|| assert_eq!(clock.now(), at));
		});

		first.block_on(async {
			tokio::time::advance(Duration::from_secs(5)).await;
			assert_eq!(Clock::current(), clock);
		});
		assert_eq!(clock.now(), at.saturating_add(Duration::from_secs(5)));
	}

	/// An installed manual clock is read wherever its capture goes.
	#[test]
	fn an_installed_clock_reads_the_same_everywhere() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		let manual = crate::clock::Manual::new().install(runtime.handle());
		let clock = runtime.block_on(async { Clock::current() });
		manual.advance(Duration::from_secs(7));
		assert_eq!(clock.now(), manual.now());
		assert_eq!(clock.wall(), manual.wall());
		paused().block_on(async { assert_eq!(clock.now(), manual.now()) });
	}

	/// A capture inside the simulator reads simulated time, and one on a plain thread reads the
	/// host's even from inside the simulator.
	#[test]
	fn the_simulator_and_the_host_stay_apart() {
		let host = Clock::current();
		crate::clock::sim::run(async move {
			let sim = Clock::current();
			crate::clock::sleep(Duration::from_secs(10)).await;
			assert_eq!(
				sim.now(),
				crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(10))
			);
			assert_eq!(sim.wall(), crate::clock::Manual::WALL_START + Duration::from_secs(10));
			assert!(host.now() > crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(1 << 31)));
			assert_ne!(sim, host);
		});
	}

	/// The host's suspend clocks read, and its sleep never shrinks beyond the gap between two reads.
	#[test]
	#[cfg_attr(miri, ignore = "reads the host's suspend clock, which Miri does not support")]
	fn the_host_suspend_reads() {
		let host = Clock::current();
		let slept = host.suspended();
		assert!(host.suspended() + Duration::from_micros(100) >= slept);
	}

	/// The raw clock read agrees with std's reading of the same clock.
	#[test]
	#[cfg(all(
		feature = "unsafe",
		any(target_os = "linux", target_os = "android", target_vendor = "apple")
	))]
	#[cfg_attr(miri, ignore = "reads the host's wall clock, which Miri isolates")]
	fn the_raw_host_clock_matches_std() {
		use crate::clock::{Wall, runtime};

		let before = runtime::wall();
		let raw = Wall::UNIX_EPOCH + runtime::host_clock(libc::CLOCK_REALTIME);
		let after = runtime::wall();
		// Slack for the host stepping its wall time between reads.
		let slack = Duration::from_secs(60);
		assert!(
			before <= raw + slack && raw <= after + slack,
			"{before:?} <= {raw:?} <= {after:?}"
		);
	}

	/// A simulated suspend counts as suspended without moving the instant.
	#[test]
	fn a_suspend_is_counted_apart_from_the_instant() {
		crate::clock::sim::run(async {
			let clock = Clock::current();
			let start = clock.now();
			crate::clock::sim::suspend(Duration::from_secs(3600));
			assert_eq!(clock.now(), start);
			assert_eq!(clock.suspended(), Duration::from_secs(3600));
			assert_eq!(
				clock.wall(),
				crate::clock::Manual::WALL_START + Duration::from_secs(3600)
			);
		});
	}

	/// A queue entered on a thread is read through the clock it is advanced from.
	#[test]
	fn an_entered_queue_captures_its_clock() {
		crate::clock::sim::run(async {
			let deadlines = crate::clock::Deadlines::new(crate::clock::now());
			crate::clock::sim::attach(&deadlines);
			let clock = {
				let _entered = deadlines.enter();
				Clock::current()
			};
			assert_eq!(clock, Clock::current());
		});
	}

	/// A queue entered on a runtime with no installed clock, as an io_uring worker
	/// enters one, is advanced from the host's clock, so that is its capture.
	#[test]
	fn an_entered_queue_on_a_runtime_captures_the_host() {
		let host = Clock::current();
		let runtime = paused();
		let _runtime = runtime.enter();
		assert_ne!(Clock::current(), host, "a paused runtime is a clock of its own");
		let deadlines = crate::clock::Deadlines::new(crate::clock::now());
		let _entered = deadlines.enter();
		assert_eq!(Clock::current(), host);
	}
}

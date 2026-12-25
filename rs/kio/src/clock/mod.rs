//! One clock: logical instants, wall time, deadlines, timers, and a deterministic simulator.
//!
//! - [`Instant`] is a logical point on the monotonic clock, in nanoseconds from
//!   the clock's origin, with [`std::time::Instant`]'s methods. [`Wall`] is
//!   wall time from the same clock, kept a separate type so wall time never
//!   measures elapsed time.
//! - Caller-driven state machines take `now` and never read a clock. They arm
//!   [`Deadline`]s on a [`Deadlines`] queue, and tests step them with a
//!   [`Manual`] clock.
//! - Async code reads the ambient clock: [`now`], [`wall`], [`sleep`],
//!   [`sleep_until`], [`timeout`], [`interval`], and `drive` (with the `async`
//!   feature) resolve to the current runtime's clock. That is tokio's (paused tokio included), the
//!   simulator inside `sim::run`, and a [`Deadlines`] queue on a thread that
//!   [entered](Deadlines::enter) it, which is how a runtime that reads the host
//!   clock itself (an io_uring worker) becomes a backend.
//! - [`Clock::current`] captures the ambient clock, so stamps taken through it
//!   keep one timeline whichever thread or runtime takes them.
//!
//! On native targets, `runtime` arms timers on tokio's clock. On wasm or without it, reads fall back
//! to std. Enter [`LiveDeadlines`] to drive host timers from your event loop instead.
//! Without either backend, creating a host timer panics. With `KIO_DENY_HOST_TIMERS=1` in the
//! environment, a host timer that waits exits the process, so a test that waits on
//! real time fails every run; with `KIO_DENY_HOST_WALL=1`, so does reading [`wall`] or [`origin`]
//! where it resolves to the host's wall clock (an unpaused runtime, a plain thread, [`LiveDeadlines`], or a
//! [`Deadlines`] queue with neither its own wall time nor an installed clock). One that needs real time calls [`host_time`].
//!
//! On native targets the `manual` feature adds `Manual::install`, which makes a [`Manual`] clock
//! the ambient clock of one tokio runtime. It moves only when told to, never on
//! idle, so a test harness outside the runtime decides when native time passes.
//!
//! - [`rng`] and [`seed`] are the ambient randomness, so a simulated run that jitters
//!   its timers still replays.
//!
//! The `sim` feature adds the `sim` module, a deterministic executor whose clock
//! starts at [`Instant::ZERO`] and whose randomness comes from one seed, and the
//! `#[kio::test]` attribute that runs an `async fn` test on it. Enable it for
//! dev-dependencies only.
//!
//! The `serde` feature adds `serde::UnixSeconds`, matching existing integer
//! Unix-second JSON encodings for wall times.

mod captured;
mod deadline;
#[cfg(all(feature = "manual", not(target_family = "wasm")))]
mod installed;
mod instant;
mod manual;
mod random;
mod runtime;
#[cfg(feature = "serde")]
pub mod serde;
#[cfg(feature = "sim")]
pub mod sim;
mod timer;
mod wall;

pub use captured::Clock;
pub use deadline::{Deadline, Deadlines, Entered, LiveDeadlines};
#[cfg(all(feature = "manual", not(target_family = "wasm")))]
pub use installed::Installed;
pub use instant::Instant;
pub use manual::Manual;
pub use random::{Rng, rng, seed};
pub use runtime::host_time;
#[cfg(feature = "async")]
pub use timer::drive;
pub use timer::{
	Elapsed, Interval, MissedTickBehavior, Sleep, Timeout, interval, interval_at, sleep, sleep_until, timeout,
	timeout_at,
};
pub use wall::{OutOfRange, Wall, WallMap};

/// The current instant on the ambient clock.
pub fn now() -> Instant {
	if let Some(now) = deadline::now() {
		return now;
	}
	#[cfg(feature = "sim")]
	if let Some(now) = sim::now() {
		return now;
	}
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	if let Some(clock) = installed::current() {
		return clock.now();
	}
	runtime::now()
}

/// The current wall time on the ambient clock.
///
/// A paused tokio runtime's wall time moves exactly with its instants, from [`origin`], so it
/// misses any correction to the host's wall clock since; use the simulator to step or drift it.
///
/// # Panics
///
/// When the host's wall clock reads before 1970.
pub fn wall() -> Wall {
	if let Some(wall) = deadline::wall() {
		return wall;
	}
	#[cfg(feature = "sim")]
	if let Some(wall) = sim::wall() {
		return wall;
	}
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	if let Some(clock) = installed::current() {
		return clock.wall();
	}
	runtime::runtime_wall()
}

/// The ambient clock's origin: an instant and its wall time, fixed at the first read.
///
/// It maps instants onto wall time and, unlike [`wall`], does not move after a clock
/// correction. It is a pair rather than the wall time of instant zero, as `@moq/clock`'s
/// `origin()` returns, since a runtime clock's instant zero predates 1970 and so has no
/// [`Wall`].
pub fn origin() -> (Instant, Wall) {
	if let Some(origin) = deadline::origin() {
		return origin;
	}
	#[cfg(feature = "sim")]
	if let Some(anchor) = sim::anchor() {
		return anchor;
	}
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	if let Some(clock) = installed::current() {
		return clock.anchor();
	}
	runtime::anchor()
}

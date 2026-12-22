use std::{
	fmt,
	future::{Future, IntoFuture},
	pin::Pin,
	task::{Context, Poll, Waker},
	time::Duration,
};

use crate::clock::Instant;

/// A future that completes once the ambient clock reaches an instant.
///
/// Bound to the clock current when it was created, so poll it there: instants
/// from different clocks don't compare. Dropping it cancels it.
pub struct Sleep {
	/// `None` past the clock's range: the timer is never polled, so it never fires.
	at: Option<Instant>,
	timer: Timer,
	/// Who polled it while it never fires, woken when a reset re-arms it.
	parked: Option<Waker>,
}

// Only 64-bit pointers push the queue's timer past clippy's size threshold.
#[cfg_attr(
	all(
		not(any(all(feature = "runtime", not(target_family = "wasm")), feature = "sim")),
		target_pointer_width = "64"
	),
	expect(
		clippy::large_enum_variant,
		reason = "one per sleep; without `runtime` or `sim`, no other timer is as large as the queue's"
	)
)]
enum Timer {
	Queue(crate::clock::deadline::Timer),
	Host(crate::clock::runtime::Timer),
	#[cfg(feature = "sim")]
	Sim(crate::clock::sim::Timer),
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	Installed(crate::clock::installed::Timer),
}

impl Timer {
	fn new(at: Option<Instant>) -> Self {
		if let Some(deadlines) = crate::clock::deadline::entered() {
			return Self::Queue(crate::clock::deadline::Timer::new(&deadlines, at));
		}
		// The other backends park a never-firing timer at the end of time, unpolled.
		let end = at.unwrap_or(Instant::MAX);
		#[cfg(feature = "sim")]
		if let Some(timer) = crate::clock::sim::Timer::new(end) {
			return Self::Sim(timer);
		}
		#[cfg(all(feature = "manual", not(target_family = "wasm")))]
		if let Some(clock) = crate::clock::installed::current() {
			return Self::Installed(crate::clock::installed::Timer::new(clock, end));
		}
		Self::Host(crate::clock::runtime::Timer::new(end))
	}
}

/// Complete once the ambient clock reaches `at`; at once if it already has.
pub fn sleep_until(at: Instant) -> Sleep {
	Sleep::new(Some(at))
}

/// Complete once `duration` has passed on the ambient clock.
///
/// A duration past the clock's range never completes.
pub fn sleep(duration: Duration) -> Sleep {
	Sleep::new(crate::clock::now().checked_add(duration))
}

impl Sleep {
	/// A sleep on the ambient clock's backend, never firing for `None`.
	///
	/// Armed for its own instant from the start: arming the reached `now` first would
	/// fire a queue's deadline at once and wake the queue's owner for nothing.
	fn new(at: Option<Instant>) -> Self {
		Self {
			at,
			timer: Timer::new(at),
			parked: None,
		}
	}

	/// A sleep on an installed clock, whichever thread polls it.
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	pub(crate) fn installed(clock: crate::clock::Installed, at: Instant) -> Self {
		Self {
			at: Some(at),
			timer: Timer::Installed(crate::clock::installed::Timer::new(clock, at)),
			parked: None,
		}
	}

	/// The instant this completes at, or the clock's last instant for one that never does.
	pub fn deadline(&self) -> Instant {
		self.at.unwrap_or(Instant::MAX)
	}

	/// Complete at `at` instead, re-arming if it already completed.
	pub fn reset(&mut self, at: Instant) {
		self.set(Some(at));
	}

	/// Re-arm on the same backend, or never fire (`None`).
	fn set(&mut self, at: Option<Instant>) {
		self.at = at;
		// A never-firing sleep parks its timer at the end of time, unpolled, so it arms
		// nothing. A queue's deadline disarms instead, so the queue's owner never parks
		// on it.
		let end = at.unwrap_or(Instant::MAX);
		match &mut self.timer {
			Timer::Queue(timer) => timer.set(at),
			Timer::Host(timer) => timer.reset(end),
			#[cfg(feature = "sim")]
			Timer::Sim(timer) => timer.reset(end),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Timer::Installed(timer) => timer.reset(end),
		}
		// The reset may come from another task than the one parked here.
		if let Some(parked) = self.parked.take() {
			parked.wake();
		}
	}
}

impl Future for Sleep {
	type Output = ();

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
		if self.at.is_none() {
			self.parked = Some(cx.waker().clone());
			return Poll::Pending;
		}
		// Each backend compares against its own clock, not the poller's.
		match &mut self.timer {
			Timer::Queue(timer) => timer.poll(cx),
			Timer::Host(timer) => timer.poll(cx),
			#[cfg(feature = "sim")]
			Timer::Sim(timer) => timer.poll(cx),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Timer::Installed(timer) => timer.poll(cx),
		}
	}
}

impl fmt::Debug for Sleep {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Sleep").field("deadline", &self.at).finish()
	}
}

/// [`timeout`] ran out before its future completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("deadline elapsed")
	}
}

impl std::error::Error for Elapsed {}

/// Run `future` for at most `duration` on the ambient clock, counted from this call.
///
/// The future is polled first, so one that is already ready wins even at a zero duration.
pub fn timeout<F: IntoFuture>(duration: Duration, future: F) -> Timeout<F::IntoFuture> {
	Timeout {
		future: Box::pin(future.into_future()),
		sleep: sleep(duration),
	}
}

/// Run `future` until `deadline` on the ambient clock.
///
/// The future is polled first, so one that is already ready wins even past the deadline.
pub fn timeout_at<F: IntoFuture>(deadline: Instant, future: F) -> Timeout<F::IntoFuture> {
	Timeout {
		future: Box::pin(future.into_future()),
		sleep: sleep_until(deadline),
	}
}

/// The future [`timeout`] and [`timeout_at`] return.
pub struct Timeout<F> {
	future: Pin<Box<F>>,
	sleep: Sleep,
}

impl<F: Future> Future for Timeout<F> {
	type Output = Result<F::Output, Elapsed>;

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		if let Poll::Ready(output) = self.future.as_mut().poll(cx) {
			return Poll::Ready(Ok(output));
		}
		Pin::new(&mut self.sleep).poll(cx).map(|()| Err(Elapsed))
	}
}

/// What an [`Interval`] does about ticks it missed because it was not polled in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissedTickBehavior {
	/// Fire every missed tick at once, keeping the original schedule.
	#[default]
	Burst,
	/// Fire one tick now and schedule the rest a full period from it.
	Delay,
	/// Fire one tick now and resume the original schedule at its next tick.
	Skip,
}

/// Ticks on the ambient clock every period.
pub struct Interval {
	sleep: Sleep,
	period: Duration,
	missed: MissedTickBehavior,
}

/// Tick every `period` on the ambient clock; the first tick completes at once.
///
/// # Panics
///
/// When `period` is zero.
pub fn interval(period: Duration) -> Interval {
	interval_at(crate::clock::now(), period)
}

/// Tick every `period` on the ambient clock, the first tick at `start`.
///
/// # Panics
///
/// When `period` is zero.
pub fn interval_at(start: Instant, period: Duration) -> Interval {
	assert!(!period.is_zero(), "interval period must be non-zero");
	Interval {
		sleep: sleep_until(start),
		period,
		missed: MissedTickBehavior::default(),
	}
}

impl Interval {
	/// Wait for the next tick, returning the instant it was scheduled for.
	#[cfg(feature = "async")]
	pub async fn tick(&mut self) -> Instant {
		std::future::poll_fn(|cx| self.poll_tick(cx)).await
	}

	/// Poll for the next tick, returning the instant it was scheduled for.
	pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
		if Pin::new(&mut self.sleep).poll(cx).is_pending() {
			return Poll::Pending;
		}
		let scheduled = self.sleep.deadline();
		let now = crate::clock::now();
		// A tick past the clock's range never comes.
		let next = scheduled.checked_add(self.period).and_then(|next| {
			if next > now {
				return Some(next);
			}
			match self.missed {
				MissedTickBehavior::Burst => Some(next),
				MissedTickBehavior::Delay => now.checked_add(self.period),
				MissedTickBehavior::Skip => {
					// Back on the original schedule: its first tick after now.
					let into = now.duration_since(scheduled).as_nanos() % self.period.as_nanos();
					let into = Duration::from_nanos(into as u64);
					now.checked_add(self.period - into)
				}
			}
		});
		self.sleep.set(next);
		Poll::Ready(scheduled)
	}

	/// Set what happens to missed ticks.
	pub fn set_missed_tick_behavior(&mut self, missed: MissedTickBehavior) {
		self.missed = missed;
	}

	/// The time between ticks.
	pub fn period(&self) -> Duration {
		self.period
	}
}

/// Run a caller-driven state machine on the ambient clock until it returns an error.
///
/// `poll` is called with the current instant and returns when it next wants to be
/// polled: `Ok(Some(at))` by `at` or on a wake, `Ok(None)` only on a wake. An `at` later
/// than the one asked before takes effect once the earlier timer fires, so `poll` may be
/// called at that earlier instant first.
#[cfg(feature = "async")]
pub async fn drive<E>(mut poll: impl FnMut(Instant, &crate::Waiter) -> Result<Option<Instant>, E> + Unpin) -> E {
	let mut timer: Option<Sleep> = None;
	crate::wait(move |waiter| {
		loop {
			let now = crate::clock::now();
			let at = match poll(now, waiter) {
				Ok(Some(at)) => at,
				Ok(None) => {
					timer = None;
					return Poll::Pending;
				}
				Err(err) => return Poll::Ready(err),
			};
			let sleep = timer.get_or_insert_with(|| sleep_until(at));
			// A sleep still ahead of a later `at` only polls early, which the contract
			// allows: keep it rather than postpone, so a deadline that moved later without
			// waking the machine re-arms nothing until the sleep fires.
			let armed = sleep.deadline();
			if at < armed || (at != armed && armed <= now) {
				sleep.reset(at);
			}
			if waiter.poll_future(Pin::new(sleep)).is_pending() {
				return Poll::Pending;
			}
		}
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Test builds enable `sim`, so this also proves the simulator backend does not
	/// make the ambient timers `!Send` for code that spawns them on tokio.
	#[test]
	fn timers_are_send() {
		fn send<T: Send>() {}
		send::<Sleep>();
		send::<Interval>();
		send::<Timeout<std::future::Ready<()>>>();
	}

	/// An overflowed sleep keeps the backend it was created on, so resetting it
	/// outside its runtime re-arms that runtime's timer.
	#[cfg(all(feature = "runtime", not(target_family = "wasm")))]
	#[test]
	fn an_overflowed_sleep_resets_on_its_own_clock() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap();
		let (mut sleep, at) = runtime.block_on(async {
			(
				sleep(Duration::MAX),
				crate::clock::now().saturating_add(Duration::from_secs(1)),
			)
		});
		sleep.reset(at);
		runtime.block_on(sleep);
	}
}

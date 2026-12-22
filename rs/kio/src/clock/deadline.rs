use std::{
	cell::{Cell, RefCell},
	collections::BTreeMap,
	marker::PhantomData,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	task::{Context, Poll},
	time::Duration,
};

use crate::clock::{Instant, Wall};

thread_local! {
	/// The queue [`Deadlines::enter`] made this thread's ambient clock.
	static ENTERED: RefCell<Option<Deadlines>> = const { RefCell::new(None) };
	/// The live [`Entered`] guards on this thread, innermost last.
	static GUARDS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
	/// The id the next [`Entered`] guard on this thread takes.
	static NEXT_GUARD: Cell<u64> = const { Cell::new(0) };
}

/// A deadline queue for caller-driven code, advanced only by the instants it is handed.
///
/// A state machine polled with `poll(now, waiter)` owns one: each poll calls
/// [`advance`](Self::advance) with `now`, polls its work (which arms and polls
/// [`Deadline`]s), then [`park`](Self::park)s, returning the earliest deadline as
/// the instant it next wants to be polled by. Clones share the queue.
///
/// A runtime that reads the host clock itself, such as an io_uring worker, also
/// [`enter`](Self::enter)s its queue to make it the thread's ambient clock.
#[derive(Clone)]
pub struct Deadlines(Arc<Queue>);

struct Queue {
	/// The latest instant the queue was handed, readable without the lock. Only
	/// written under it, so a reader holding the lock sees the instant it moved to.
	now: AtomicU64,
	state: Mutex<State>,
	source: Source,
}

/// The queue's time source.
enum Source {
	/// Read the host at each use, including when a timer outlives its entry guard.
	Live(fn() -> Instant),
	/// Its own, fixed to a starting pair and moving with the instants the queue is handed.
	Own((Instant, Wall)),
	/// The clock installed where the queue was made, so its wall and instants come from one clock.
	#[cfg(all(feature = "manual", not(target_family = "wasm")))]
	Installed(crate::clock::Installed),
	/// Whatever the thread would read without the queue.
	Ambient,
}

struct State {
	/// Orders deadlines armed for the same instant by when they were armed.
	next: u64,
	armed: BTreeMap<(Instant, u64), Arc<Mutex<crate::WaiterList>>>,
	/// The owner's poll, woken when a deadline armed outside it becomes the earliest,
	/// so the owner never sleeps past a deadline it did not see.
	owner: crate::WaiterList,
}

impl State {
	fn due(&mut self, now: Instant) -> Vec<Arc<Mutex<crate::WaiterList>>> {
		let mut due = Vec::new();
		while self.armed.first_key_value().is_some_and(|((at, _), _)| *at <= now) {
			due.push(self.armed.pop_first().unwrap().1);
		}
		due
	}
}

fn wake_due(due: Vec<Arc<Mutex<crate::WaiterList>>>) {
	for waiters in due {
		// A wake may poll the timer or re-enter the event loop.
		let mut ready = waiters.lock().unwrap().take();
		ready.wake();
	}
}

impl Queue {
	fn now(&self) -> Instant {
		match self.source {
			Source::Live(read) => read(),
			_ => Instant::from_nanos(self.now.load(Ordering::Acquire)),
		}
	}
}

/// Ambient timers for an event loop that schedules its own host alarm.
///
/// Keep the [entry guard](Self::enter) alive across calls. After processing work,
/// [park](Self::park) and schedule one alarm for the returned instant, if any.
/// Have the waiter enqueue another turn to update the alarm. When the alarm
/// rings, call [fire](Self::fire), process woken tasks and park again.
/// Round alarms up to the host's timer resolution. Clones share the queue.
///
/// Requires a host that implements std's clocks, such as WASI with
/// `clock_time_get`. Bare `wasm32-unknown-unknown` lacks those clocks.
#[derive(Clone)]
pub struct LiveDeadlines {
	queue: Deadlines,
}

impl LiveDeadlines {
	/// An empty queue on the host monotonic clock, independent of any runtime.
	pub fn new() -> Self {
		Self {
			queue: Deadlines::from_source(super::runtime::host_now(), Source::Live(super::runtime::host_now)),
		}
	}

	/// Read live host time and arm ambient sleeps here until the guard drops.
	/// Nest with [`Deadlines::enter`] in reverse drop order, even without the `runtime` feature.
	pub fn enter(&self) -> Entered {
		self.queue.enter()
	}

	/// Return the earliest deadline and register for an earlier arm or an
	/// already elapsed one. The first such arm wakes the waiter until re-parked.
	/// Cancellation and postponement can leave an early alarm, safe to fire.
	pub fn park(&self, waiter: &crate::Waiter) -> Option<Instant> {
		self.queue.park(waiter)
	}

	/// The earliest armed deadline, without registering for changes.
	pub fn next(&self) -> Option<Instant> {
		self.queue.next()
	}

	/// Wake all timers due at one reading of the host clock.
	pub fn fire(&self) {
		let mut state = self.queue.0.state.lock().unwrap();
		let due = state.due(self.queue.now());
		drop(state);
		if !due.is_empty() {
			super::runtime::live_fired();
		}
		wake_due(due);
	}
}

impl Default for LiveDeadlines {
	fn default() -> Self {
		Self::new()
	}
}

impl Deadlines {
	/// A queue at `now`, whose wall time while entered is that of the clock installed on the
	/// runtime it is made in, if any, and otherwise the clock the thread would read.
	pub fn new(now: Instant) -> Self {
		#[cfg(all(feature = "manual", not(target_family = "wasm")))]
		if let Some(installed) = crate::clock::installed::current() {
			return Self::from_source(now, Source::Installed(installed));
		}
		Self::from_source(now, Source::Ambient)
	}

	/// A queue at `now` with a wall time of its own, reading `wall` at `now` and moving with the
	/// instants the queue is handed.
	///
	/// While it is entered, [`wall`](crate::clock::wall) reads it, [`origin`](crate::clock::origin)
	/// is `(now, wall)`, and [`Clock::current`](crate::clock::Clock::current) captures the queue.
	/// For a caller-driven harness that needs neither a runtime nor an installed clock.
	pub fn with_wall(now: Instant, wall: Wall) -> Self {
		Self::from_source(now, Source::Own((now, wall)))
	}

	fn from_source(now: Instant, source: Source) -> Self {
		Self(Arc::new(Queue {
			now: AtomicU64::new(now.to_nanos()),
			state: Mutex::new(State {
				next: 0,
				armed: BTreeMap::new(),
				owner: crate::WaiterList::new(),
			}),
			source,
		}))
	}

	/// Move to `now`, waking every deadline at or before it, in arming order.
	///
	/// The owner is polling from here until [`Self::park`], which reads every
	/// deadline armed meanwhile, so it drops its registration rather than wake
	/// itself. Taken rather than replaced: a new list's serial would cost the
	/// owner's waiter its records of every other list it is parked on.
	///
	/// # Panics
	///
	/// When `now` is earlier than the queue's current instant.
	pub fn advance(&self, now: Instant) {
		self.advance_to(now, true);
	}

	/// Move to `now` from outside the owner's poll, as the simulator does, leaving
	/// the owner registered.
	#[cfg(feature = "sim")]
	pub(crate) fn sync(&self, now: Instant) {
		self.advance_to(now, false);
	}

	fn advance_to(&self, now: Instant, polling: bool) {
		let due = {
			let mut state = self.0.state.lock().unwrap();
			if now < self.0.now() {
				// Unlocked first: a poisoned queue would turn every armed deadline's
				// drop into a second panic, aborting the unwind.
				drop(state);
				panic!("time moved backwards");
			}
			self.0.now.store(now.to_nanos(), Ordering::Release);
			if polling {
				drop(state.owner.take());
			}
			state.due(now)
		};
		wake_due(due);
	}

	/// The earliest armed deadline, registering `waiter` to be woken when an earlier
	/// one is armed. Ends the poll [`Self::advance`] began: one lock, so a deadline
	/// armed elsewhere is either reported here or wakes the owner.
	pub fn park(&self, waiter: &crate::Waiter) -> Option<Instant> {
		let mut state = self.0.state.lock().unwrap();
		waiter.register(&mut state.owner);
		state.armed.first_key_value().map(|((at, _), _)| *at)
	}

	/// The earliest armed deadline, without registering for changes.
	pub fn next(&self) -> Option<Instant> {
		self.0
			.state
			.lock()
			.unwrap()
			.armed
			.first_key_value()
			.map(|((at, _), _)| *at)
	}

	/// The latest instant the queue was handed.
	pub fn now(&self) -> Instant {
		self.0.now()
	}

	/// Make this queue the calling thread's ambient clock until the guard drops.
	///
	/// While entered, [`now`](crate::clock::now) reads the instant last handed to
	/// [`advance`](Self::advance), and [`sleep`](crate::clock::sleep) and the other ambient
	/// timers arm [`Deadline`]s here. Wall time is the queue's own when made
	/// [`with_wall`](Self::with_wall), else as [`new`](Self::new) describes. For a runtime that advances the queue from its own reading of the
	/// clock, so nothing it runs reads that clock again.
	pub fn enter(&self) -> Entered {
		let previous = ENTERED.with(|entered| entered.replace(Some(self.clone())));
		let id = NEXT_GUARD.with(|next| next.replace(next.get() + 1));
		GUARDS.with(|guards| guards.borrow_mut().push(id));
		Entered {
			previous,
			id,
			thread: PhantomData,
		}
	}
}

/// Keeps a [`Deadlines`] or [`LiveDeadlines`] queue the thread's ambient clock; dropping it restores the one before.
///
/// Guards must drop in reverse order of entering. Dropping one while a later
/// guard is still live restores the clock from before it, retires the later
/// guards (their drops do nothing), and panics.
#[must_use = "the queue stops being the ambient clock when this drops"]
pub struct Entered {
	previous: Option<Deadlines>,
	/// This guard's entry in the thread's live guards.
	id: u64,
	/// Restores the thread it was entered on.
	thread: PhantomData<*const ()>,
}

impl Drop for Entered {
	fn drop(&mut self) {
		let retired_later = GUARDS.with(|guards| {
			let mut guards = guards.borrow_mut();
			// Gone already: an outer guard dropped out of order retired this one.
			let index = guards.iter().position(|id| *id == self.id)?;
			let later = guards.len() - index - 1;
			guards.truncate(index);
			Some(later)
		});
		let Some(later) = retired_later else { return };
		// The state is repaired before any panic, so a caught panic leaves no
		// retired queue as the ambient clock.
		let previous = self.previous.take();
		ENTERED.with(|entered| *entered.borrow_mut() = previous);
		if later > 0 && !std::thread::panicking() {
			panic!("an Entered guard dropped while a later one is still live");
		}
	}
}

impl std::fmt::Debug for Entered {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Entered").finish_non_exhaustive()
	}
}

/// The instant of the queue entered on this thread, if any.
pub(crate) fn now() -> Option<Instant> {
	ENTERED.with(|entered| entered.borrow().as_ref().map(Deadlines::now))
}

/// The wall time of the queue entered on this thread, if it has its own or an installed clock's.
pub(crate) fn wall() -> Option<Wall> {
	ENTERED.with(|entered| entered.borrow().as_ref().and_then(Deadlines::wall))
}

/// The origin of the queue entered on this thread, if it has its own or an installed clock's.
pub(crate) fn origin() -> Option<(Instant, Wall)> {
	ENTERED.with(|entered| {
		let entered = entered.borrow();
		match &entered.as_ref()?.0.source {
			Source::Live(_) => Some(super::runtime::host_anchor()),
			Source::Own(anchor) => Some(*anchor),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => Some(clock.anchor()),
			Source::Ambient => None,
		}
	})
}

/// The installed clock behind the queue entered on this thread, if any.
#[cfg(all(feature = "manual", not(target_family = "wasm")))]
pub(crate) fn installed() -> Option<crate::clock::Installed> {
	ENTERED.with(|entered| match &entered.borrow().as_ref()?.0.source {
		Source::Installed(clock) => Some(clock.clone()),
		_ => None,
	})
}

impl Deadlines {
	/// The queue's wall time, if it has its own or an installed clock's.
	pub(crate) fn wall(&self) -> Option<Wall> {
		match &self.0.source {
			Source::Live(_) => Some(super::runtime::host_wall()),
			Source::Own((at, wall)) => Some(wall.saturating_add(self.now().saturating_duration_since(*at))),
			#[cfg(all(feature = "manual", not(target_family = "wasm")))]
			Source::Installed(clock) => Some(clock.wall()),
			Source::Ambient => None,
		}
	}

	pub(super) fn live(&self) -> bool {
		matches!(self.0.source, Source::Live(_))
	}

	/// Whether the queue keeps a wall time of its own.
	pub(crate) fn owns_wall(&self) -> bool {
		matches!(self.0.source, Source::Own(_))
	}

	/// Whether `other` shares this queue.
	pub(crate) fn same(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

/// The queue entered on this thread, if any.
pub(crate) fn entered() -> Option<Deadlines> {
	ENTERED.with(|entered| entered.borrow().clone())
}

/// A queue the simulator keeps in step without keeping it alive.
#[cfg(feature = "sim")]
pub(crate) struct WeakDeadlines(std::sync::Weak<Queue>);

#[cfg(feature = "sim")]
impl WeakDeadlines {
	pub(crate) fn new(deadlines: &Deadlines) -> Self {
		Self(Arc::downgrade(&deadlines.0))
	}

	pub(crate) fn upgrade(&self) -> Option<Deadlines> {
		self.0.upgrade().map(Deadlines)
	}

	/// Whether this is `deadlines`' queue.
	pub(crate) fn is(&self, deadlines: &Deadlines) -> bool {
		std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&deadlines.0))
	}
}

/// The [`Deadline`] behind an ambient [`Sleep`](crate::clock::Sleep) on an entered queue,
/// with the waiter its polls register.
pub(crate) struct Timer {
	deadline: Deadline,
	park: crate::Park,
}

impl Timer {
	pub(crate) fn new(deadlines: &Deadlines, at: Option<Instant>) -> Self {
		let mut deadline = Deadline::new(deadlines);
		deadline.set(at);
		Self {
			deadline,
			park: crate::Park::default(),
		}
	}

	pub(crate) fn set(&mut self, at: Option<Instant>) {
		self.deadline.set(at);
	}

	pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
		self.park.poll(cx, |waiter| self.deadline.poll(waiter))
	}
}

/// A re-armable deadline on [`Deadlines`].
///
/// Arm it, poll it from a `poll_*` function, re-arm or disarm as the deadline
/// moves. Re-setting the instant it already holds does nothing, so a poll loop can
/// recompute its deadline every turn without restarting the countdown. Dropping it
/// disarms it.
pub struct Deadline {
	deadlines: Deadlines,
	key: Option<(Instant, u64)>,
	at: Option<Instant>,
	waiters: Arc<Mutex<crate::WaiterList>>,
}

impl Deadline {
	/// A disarmed deadline, which never fires until [`set`](Self::set) arms it.
	pub fn new(deadlines: &Deadlines) -> Self {
		Self {
			deadlines: deadlines.clone(),
			key: None,
			at: None,
			waiters: Arc::new(Mutex::new(crate::WaiterList::new())),
		}
	}

	/// A deadline armed for `duration` past the queue's [`now`](Deadlines::now).
	///
	/// A duration the clock cannot represent (e.g. [`Duration::MAX`]) leaves the
	/// deadline disarmed, so it never fires rather than panicking on the overflow.
	pub fn after(deadlines: &Deadlines, duration: Duration) -> Self {
		let mut deadline = Self::new(deadlines);
		deadline.set(deadlines.now().checked_add(duration));
		deadline
	}

	/// Arm, re-arm, or disarm (`None`) the deadline.
	///
	/// Re-arming an elapsed deadline for a later instant makes it pend again;
	/// arming one for an instant already reached makes it fire at once.
	pub fn set(&mut self, at: Option<Instant>) {
		if self.at == at {
			return;
		}
		let mut state = self.deadlines.0.state.lock().unwrap();
		let previous = self.key.take().and_then(|key| state.armed.remove(&key).map(|_| key.0));
		self.at = at;
		let Some(at) = at else { return };
		if at <= self.deadlines.0.now() {
			// Already reached: wake whoever is parked on it, and the owner in case
			// nobody polled it yet, so it fires now.
			let mut owner = state.owner.take();
			drop(state);
			let mut ready = self.waiters.lock().unwrap().take();
			ready.wake();
			owner.wake();
			return;
		}
		let key = (at, state.next);
		state.next += 1;
		self.key = Some(key);
		state.armed.insert(key, self.waiters.clone());
		// A new arm is progress to the simulator's lost-wakeup probe, as a sleep's is.
		#[cfg(feature = "sim")]
		crate::clock::sim::event();
		// Moving a live alarm later leaves the old host alarm early but safe.
		let postponed = self.deadlines.live() && previous.is_some_and(|old| old < at);
		if !postponed && state.armed.first_key_value().is_some_and(|(first, _)| *first == key) {
			let mut owner = state.owner.take();
			drop(state);
			owner.wake();
		}
	}

	/// The instant this fires at, or `None` while disarmed.
	pub fn deadline(&self) -> Option<Instant> {
		self.at
	}

	/// `Ready` once the queue reaches the armed instant, registering `waiter`
	/// otherwise. Fused until re-armed; a disarmed deadline never fires.
	pub fn poll(&mut self, waiter: &crate::Waiter) -> Poll<()> {
		// Register under the queue's lock, so an `advance` past `at` either happened
		// first (and we see it) or wakes this registration. A disarmed deadline
		// registers too, so arming it for a reached instant wakes its poller.
		let mut state = self.deadlines.0.state.lock().unwrap();
		if self.at.is_some_and(|at| self.deadlines.0.now() >= at) {
			// Live time can pass the deadline before the host alarm runs.
			if self.deadlines.live()
				&& let Some(key) = self.key.take()
			{
				state.armed.remove(&key);
				drop(state);
				super::runtime::live_fired();
			}
			return Poll::Ready(());
		}
		waiter.register(&mut self.waiters.lock().unwrap());
		Poll::Pending
	}
}

impl crate::Task for Deadline {
	type Output = ();

	fn poll(&mut self, waiter: &crate::Waiter) -> Poll<()> {
		self.poll(waiter)
	}
}

impl Drop for Deadline {
	fn drop(&mut self) {
		self.set(None);
	}
}

impl std::fmt::Debug for Deadline {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Deadline").field("at", &self.at).finish()
	}
}

#[cfg(test)]
mod test;

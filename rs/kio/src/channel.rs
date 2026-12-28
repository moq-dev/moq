//! The cell every [`Producer`](crate::Producer), [`Consumer`](crate::Consumer) and
//! [`Shared`](crate::Shared) handle points at.
//!
//! The value sits under its own mutex. Beside it, a version counts published writes and
//! carries the closed flag, so the closed checks are a load. The waiter lists sit under a
//! second lock, so parking a waiter never contends with a reader of the value.
//!
//! Splitting the locks is what lets a waiter park without the value's lock, so the check
//! and the registration no longer happen atomically. The version closes that gap: every
//! publish bumps it, under the value lock, before draining a list under the waiter lock.
//! A poll reads the version alongside the value it judged, registers, and reads it again
//! under the waiter lock. Either the drain came after the registration, and wakes it, or
//! it came before, and the second read sees its bump.
//!
//! A waiter kept across polls is usually still on the value list, so re-registering it
//! would take the waiter lock only to find it there. The list's tag, which changes on every
//! drain, is mirrored beside the version: a waiter that recorded the current tag, polled at
//! an unchanged version, skips the lock. No publish since means none it could miss, and the
//! next one's drain takes the entry the tag proves is there.
//!
//! A [`Watch`](crate::Watch) keeps the version its predicate was last pending at, so a
//! re-poll at that version skips the value lock and the predicate too, and only parks.

use std::{
	fmt,
	ops::{Deref, DerefMut},
	sync::{
		Mutex, MutexGuard, PoisonError,
		atomic::{AtomicU64, Ordering},
	},
	task::Poll,
};

use crate::{
	Closed, order,
	token::{self, Held, Keyed, Target, WaitKey, WaitToken},
	waiter::{Waiter, WaiterList},
};

mod version;
use version::CLOSED;

pub(crate) struct Channel<T> {
	/// Locked by reads and writes of the value only, never to park.
	value: Mutex<T>,
	/// Two per publish, plus [`CLOSED`] once closed. Written only under `value`'s
	/// lock, so a holder of that lock reads the version matching the value it sees.
	version: AtomicU64,
	/// The value list's [tag](WaiterList::tag), stored under the waiter lock whenever it
	/// changes, so a poll can tell its waiter is still parked without that lock.
	value_tag: AtomicU64,
	waiters: Mutex<Waiters>,
	/// Waiters for a level of the value, on a channel that projects one.
	keyed: Option<Box<Keyed<T>>>,
	/// Part of the value lock's class for the debug lock-order checker.
	site: order::Site,
}

// Stop the solver at each handle instead of expanding the Arc or Weak proof
// at every level of a recursive channel graph.
macro_rules! handle_traits {
	($handle:ident { $($field:ident),+ }) => {
		// Destructure exhaustively so adding a field requires checking it too.
		const _: fn(&$handle<()>) = {
			fn check<T: Send>($handle { $($field),+ }: &$handle<T>) {
				fn require_send_sync<F: Send + Sync>(_: &F) {}
				$(require_send_sync($field);)+
			}
			check
		};

		// SAFETY: the exhaustive destructure above proves every field is Send
		// and Sync for arbitrary T: Send, including non-Sync payloads.
		unsafe impl<T: Send> Send for $handle<T> {}

		// SAFETY: the same assertion checks Sync.
		unsafe impl<T: Send> Sync for $handle<T> {}
	};
}
pub(crate) use handle_traits;

handle_traits!(Channel {
	value,
	version,
	value_tag,
	waiters,
	keyed,
	site
});

/// Waiters split by what they're waiting on, so an event only wakes the
/// waiters that care about it. The big win is per-modification writes (the hot
/// path) waking only `value`, leaving the long-lived `closed` and `consumer`
/// waiters untouched.
#[derive(Default)]
pub(crate) struct Waiters {
	/// Value changes (`poll`/`wait`). Woken on every modification.
	pub value: WaiterList,
	/// Closure (`closed`). Woken only when the channel closes.
	pub closed: WaiterList,
	/// Consumer-count changes (`wanted_changed`), in either direction.
	pub consumer: WaiterList,
}

impl<T> Channel<T> {
	/// A channel holding `value`, its lock's class named by the caller's location in debug builds.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn new(value: T) -> Self {
		Self {
			value: Mutex::new(value),
			version: AtomicU64::new(0),
			value_tag: AtomicU64::new(0),
			waiters: Mutex::default(),
			keyed: None,
			site: order::Site::caller(std::any::type_name::<T>()),
		}
	}

	/// A channel whose waiters can wait for levels of the value.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn with_levels(value: T, level: fn(&T) -> [u64; token::TOPICS]) -> Self {
		let keyed = Keyed::new(&value, level);
		Self {
			keyed: Some(Box::new(keyed)),
			..Self::new(value)
		}
	}

	/// Lock the value for reading.
	///
	/// Poisoning is ignored: a panic while the lock is held must not cascade into every
	/// other handle sharing this state, or into a double panic (and an abort) from a
	/// `Drop` that locks it.
	#[cfg_attr(debug_assertions, track_caller)]
	pub fn read(&self) -> Ref<'_, T> {
		let held = order::acquire(&self.site);
		Ref {
			value: self.value.lock().unwrap_or_else(PoisonError::into_inner),
			channel: self,
			held,
		}
	}

	/// Lock the waiter lists. Nothing takes the value's lock while holding this one, so a
	/// holder of the value's lock may take it.
	pub fn waiters(&self) -> MutexGuard<'_, Waiters> {
		self.waiters.lock().unwrap_or_else(PoisonError::into_inner)
	}

	pub fn version(&self) -> u64 {
		self.version.load(Ordering::Acquire)
	}

	pub fn is_closed(&self) -> bool {
		self.version() & CLOSED != 0
	}

	/// Run a read-only predicate under the value lock, registering `waiter` for the next
	/// change while it is pending, or handing back the guard once the channel closed.
	#[inline]
	#[cfg_attr(any(debug_assertions, feature = "sim"), track_caller)]
	pub fn poll<F, R>(&self, waiter: &Waiter, f: F) -> Poll<Result<R, Ref<'_, T>>>
	where
		F: FnOnce(&Ref<'_, T>) -> Poll<R>,
	{
		self.poll_judged(waiter, f, &mut None)
	}

	/// [`poll`](Self::poll), storing in `judged` the version `f` was pending at, an open
	/// one, so [`repoll`](Self::repoll) can tell nothing changed since. Left alone when
	/// `f` is ready or the channel closed.
	#[cfg_attr(any(debug_assertions, feature = "sim"), track_caller)]
	pub fn poll_judged<F, R>(&self, waiter: &Waiter, f: F, judged: &mut Option<u64>) -> Poll<Result<R, Ref<'_, T>>>
	where
		F: FnOnce(&Ref<'_, T>) -> Poll<R>,
	{
		let polled = self.poll_token(f);
		if let token::Poll::Pending(token) = &polled {
			*judged = Some(token.seen);
		}
		token::park(polled, waiter)
	}

	/// Judge `f` and say what to wait for, registering nothing.
	#[inline(always)]
	#[cfg_attr(any(debug_assertions, feature = "sim"), track_caller)]
	pub fn poll_token<F, R>(&self, f: F) -> token::Poll<Result<R, Ref<'_, T>>, WaitToken<Wake<'_, T>>>
	where
		F: FnOnce(&Ref<'_, T>) -> Poll<R>,
	{
		let guard = self.read();
		if let Poll::Ready(res) = f(&guard) {
			return token::Poll::Ready(Ok(res));
		}

		// Read under the lock, so it is the version of the value `f` just judged.
		let seen = self.version();
		if seen & CLOSED != 0 {
			return token::Poll::Ready(Err(guard));
		}

		drop(guard);
		token::Poll::Pending(WaitToken {
			target: Wake(self),
			seen,
			key: WaitKey::Changed,
		})
	}

	/// Compare the level with `level`, taking no lock and judging no predicate.
	#[inline]
	pub fn poll_level(&self, topic: usize, level: u64) -> token::Poll<Result<u64, Closed>, WaitToken<Wake<'_, T>>> {
		let keyed = self.keyed.as_ref().expect("the channel projects a level");
		let reached = keyed.reached(topic);
		if reached >= level {
			return token::Poll::Ready(Ok(reached));
		}
		let seen = self.version();
		if seen & CLOSED != 0 {
			// The last write may have reached it since.
			let reached = keyed.reached(topic);
			return token::Poll::Ready(if reached >= level { Ok(reached) } else { Err(Closed) });
		}
		token::Poll::Pending(WaitToken {
			target: Wake(self),
			seen,
			key: WaitKey::AtLeast(topic, level),
		})
	}

	/// Park `waiter` again without the value lock, if nothing published since `judged`,
	/// the version a pending predicate was judged at. Returns `false`, parking nothing,
	/// once something did: the predicate has to judge the new value.
	///
	/// A version that was open and is unchanged is still open, since closing bumps it.
	#[inline]
	pub fn repoll(&self, waiter: &Waiter, judged: Option<u64>) -> bool {
		let version = self.version();
		if !version::unchanged(version, judged) {
			return false;
		}
		if !waiter.holds(self.value_tag.load(Ordering::Acquire)) {
			self.park_value_cold(waiter, version);
		}
		true
	}

	/// [`park_value`](Self::park_value) kept out of line, so a [`repoll`](Self::repoll)
	/// that skips the lock stays small.
	#[inline(never)]
	fn park_value_cold(&self, waiter: &Waiter, seen: u64) {
		self.park_value(waiter, seen);
	}

	/// Register `waiter` for the next publish after `seen`, the version a pending predicate
	/// was judged at, outside the value lock.
	///
	/// A publish that landed in between already drained the list without this waiter in it,
	/// so wake it now: its task polls again and judges the new value. `f` was `FnOnce`, so
	/// re-running it here is not an option.
	///
	/// Always inlined: once [`park_value_cold`](Self::park_value_cold) calls it too, the
	/// compiler would otherwise keep it out of line, a call on every pending poll.
	#[inline(always)]
	pub fn park_value(&self, waiter: &Waiter, seen: u64) {
		// Still on the list, and nothing published since `f` judged the value.
		if waiter.holds(self.value_tag.load(Ordering::Acquire)) && self.version() == seen {
			return;
		}
		// Nothing would see a noop waiter's wake, so it needs no entry and no lock.
		if waiter.is_noop() {
			return;
		}

		let changed = {
			let mut waiters = self.waiters();
			waiter.register(&mut waiters.value);
			self.sync_tag(&waiters);
			version::raced(self.version(), seen)
		};
		if changed {
			waiter.waker().wake_by_ref();
		}
	}

	/// Mirror the value list's tag, after anything that may have changed it.
	fn sync_tag(&self, waiters: &Waiters) {
		self.value_tag.store(waiters.value.tag(), Ordering::Release);
	}

	/// Poll for closure, registering `waiter` while open.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_closed(&self, waiter: &Waiter) -> Poll<()> {
		if self.is_closed() {
			return crate::coop::ready(());
		}

		let mut waiters = self.waiters();
		waiter.register(&mut waiters.closed);
		// Closure drains this list after setting the flag, so if the drain came first
		// this sees the flag.
		if self.is_closed() {
			return crate::coop::ready(());
		}

		Poll::Pending
	}

	/// Record the level of `value`, on a channel that projects one, before
	/// [`publish`](Self::publish) and from the same holder of the value's lock.
	#[inline]
	pub(crate) fn publish_level(&self, value: &T) {
		if let Some(keyed) = &self.keyed {
			keyed.publish(value);
		}
	}

	/// Count a write, closing the channel too when `close`. Call it holding the value's
	/// lock, before [`wake`](Self::wake).
	pub(crate) fn publish(&self, close: bool) {
		#[cfg(feature = "sim")]
		crate::clock::sim::event();
		// A Shared guard can close more than once. Set the bit idempotently.
		let old = self.version.load(Ordering::Relaxed);
		self.version.store(version::publish(old, close), Ordering::Release);
	}

	/// Close the channel, from a holder of the value's lock. Caller wakes afterwards.
	pub fn close(&self, _value: &Ref<'_, T>) {
		self.publish(true);
	}

	/// Wake the value waiters after a publish, and every waiter when it closed the channel.
	/// Call it once the value's lock is released.
	pub fn wake(&self, closed: bool) {
		if let Some(keyed) = &self.keyed {
			keyed.wake(closed);
		}
		let mut lists = {
			let mut waiters = self.waiters();
			if !closed && waiters.value.is_empty() {
				// A write nobody is parked on wakes nobody, so skip moving the list out.
				// Drop any dead entries in place, or every later write would rescan them.
				waiters.value.clear();
				self.sync_tag(&waiters);
				return;
			}

			// A plain modification touches only the value waiters. Closure also resolves
			// the closed and consumer-count waiters.
			let value = waiters.value.take();
			self.sync_tag(&waiters);
			let rest = closed.then(|| [waiters.closed.take(), waiters.consumer.take()]);
			(value, rest)
		};

		lists.0.wake();
		if let Some(rest) = &mut lists.1 {
			for list in rest {
				list.wake();
			}
		}
	}

	/// What a [`WaitKey`] may read. Not a snapshot: a writer may land between two fields,
	/// each of which only moves toward meeting a key.
	#[cfg(test)]
	pub fn facts(&self) -> token::Facts {
		let generation = self.version();
		token::Facts {
			generation,
			levels: std::array::from_fn(|topic| self.keyed.as_ref().map_or(0, |keyed| keyed.reached(topic))),
			closed: generation & CLOSED != 0,
			..token::Facts::default()
		}
	}

	/// Wake the consumer-count waiters, after the count moved.
	pub fn wake_consumer(&self) {
		let mut list = self.waiters().consumer.take();
		list.wake();
	}
}

impl<T> Target for Channel<T> {
	#[inline(always)]
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		Wake(self).park(key, seen, waiter, held)
	}
}

/// A borrowed [`Channel`] as a token's target.
pub(crate) struct Wake<'a, T>(&'a Channel<T>);

impl<T> Target for Wake<'_, T> {
	#[inline(always)]
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		match key {
			WaitKey::Changed => self.0.park_value(waiter, seen),
			WaitKey::AtLeast(topic, level) => {
				let keyed = self.0.keyed.as_ref().expect("the channel projects a level");
				return keyed.park(topic, level, waiter, held, || self.0.is_closed());
			}
			// Nothing in the types stops a token from asking a channel for a queue's key.
			WaitKey::NonEmpty | WaitKey::HasSpace | WaitKey::Closed => {
				unreachable!("a channel cannot decide {key:?}")
			}
		}
		None
	}
}

impl<T: fmt::Debug> fmt::Debug for Channel<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let mut debug = f.debug_struct("Channel");
		match self.value.try_lock() {
			Ok(value) => debug.field("value", &*value),
			Err(_) => debug.field("value", &"<locked>"),
		};
		debug.field("closed", &self.is_closed()).finish()
	}
}

/// A mutable guard over the shared state.
///
/// Derefs to `T` for direct access. Automatically notifies all waiting consumers
/// when dropped if the state was accessed mutably.
pub struct Mut<'a, T> {
	// An option so it can drop, releasing the lock, before the wake.
	value: Option<MutexGuard<'a, T>>,
	channel: &'a Channel<T>,
	modified: bool,
	closing: bool,
	held: order::Held,
}

impl<'a, T> Mut<'a, T> {
	pub(crate) fn new(guard: Ref<'a, T>) -> Self {
		Self {
			value: Some(guard.value),
			channel: guard.channel,
			modified: false,
			closing: false,
			held: guard.held,
		}
	}

	/// NOTE: This takes self so it's impossible to be in a closed state.
	pub fn close(mut self) {
		self.closing = true;
		self.modified = true;
	}
}

impl<T: fmt::Debug> fmt::Debug for Mut<'_, T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Mut")
			.field("value", &**self)
			.field("modified", &self.modified)
			.finish()
	}
}

impl<T> Deref for Mut<'_, T> {
	type Target = T;

	fn deref(&self) -> &Self::Target {
		self.value.as_ref().unwrap()
	}
}

impl<T> DerefMut for Mut<'_, T> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		// If we use the &mut then notify on Drop.
		self.modified = true;
		self.value.as_mut().unwrap()
	}
}

impl<T> Drop for Mut<'_, T> {
	fn drop(&mut self) {
		let value = self.value.take();
		if !self.modified {
			return;
		}

		if let Some(value) = &value {
			self.channel.publish_level(value);
		}
		self.channel.publish(self.closing);
		// Release the value's lock before waking, so a woken reader doesn't block on it.
		drop(value);
		self.held.release();
		self.channel.wake(self.closing);
	}
}

/// A read-only guard over the shared state.
///
/// Derefs to `T` for direct access. Does not notify consumers when dropped.
pub struct Ref<'a, T> {
	value: MutexGuard<'a, T>,
	channel: &'a Channel<T>,
	held: order::Held,
}

impl<T> Ref<'_, T> {
	/// Returns `true` if the channel has been closed.
	pub fn is_closed(&self) -> bool {
		self.channel.is_closed()
	}
}

impl<T> Deref for Ref<'_, T> {
	type Target = T;

	fn deref(&self) -> &Self::Target {
		&self.value
	}
}

#[cfg(test)]
mod invariants;

#[cfg(test)]
mod tests {
	use std::{
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
		task::{Wake, Waker},
		time::Duration,
	};

	use super::*;
	use crate::Producer;

	struct Count(AtomicUsize);

	impl Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}

	fn counting() -> (Arc<Count>, Waiter) {
		let count = Arc::new(Count(AtomicUsize::new(0)));
		(count.clone(), Waiter::new(Waker::from(count)))
	}

	fn woken(count: &Count) -> usize {
		count.0.load(Ordering::SeqCst)
	}

	fn write(channel: &Channel<u32>, value: u32) {
		*Mut::new(channel.read()) = value;
	}

	fn pending(_: &Ref<'_, u32>) -> Poll<()> {
		Poll::Pending
	}

	/// A waiter still on the list re-polls without registering again, and the next
	/// publish wakes it all the same.
	#[test]
	fn a_parked_waiter_skips_registering_and_still_wakes() {
		let channel = Channel::new(0u32);
		let (count, waiter) = counting();

		assert!(channel.poll(&waiter, pending).is_pending());
		let tag = channel.value_tag.load(Ordering::Relaxed);
		assert!(waiter.holds(tag), "the first poll registers");

		assert!(channel.poll(&waiter, pending).is_pending());
		assert_eq!(channel.waiters().value.tag(), tag, "re-polling drained nothing");

		write(&channel, 1);
		assert_eq!(woken(&count), 1);
		assert!(
			!waiter.holds(channel.value_tag.load(Ordering::Relaxed)),
			"the drain moved the tag"
		);

		assert!(channel.poll(&waiter, pending).is_pending());
		write(&channel, 2);
		assert_eq!(woken(&count), 2, "the re-registration was lost");
	}

	/// A noop waiter, polled only for the answer now, parks nowhere.
	#[test]
	fn a_noop_waiter_parks_nowhere() {
		let channel = Channel::new(0u32);
		assert!(channel.poll(&Waiter::noop(), pending).is_pending());
		let producer = crate::Producer::new(0u32);
		let mut watch = crate::Watch::new(producer.consume());
		assert!(watch.poll(&Waiter::noop(), pending).is_pending());
		assert!(watch.poll(&Waiter::noop(), pending).is_pending());
		assert_eq!(channel.waiters().value.tag(), 0, "the list was registered on");
		assert_eq!(
			watch.consumer().state.waiters().value.tag(),
			0,
			"the watch's list was registered on"
		);
	}

	/// A publish that lands after the predicate judged the value, but before the waiter
	/// parks, drains a list the waiter is not on yet. Parking has to catch it.
	#[test]
	fn a_publish_before_parking_wakes_the_waiter() {
		for parked in [false, true] {
			let channel = Channel::new(0u32);
			let (count, waiter) = counting();
			if parked {
				// On the list already, so the stale tag is what sends it to the lock.
				assert!(channel.poll(&waiter, pending).is_pending());
				write(&channel, 1);
				assert!(channel.poll(&waiter, pending).is_pending());
			}

			let seen = channel.version();
			let before = woken(&count);
			write(&channel, 5);
			// Parking wakes it either way. A parked waiter was also woken by the drain, so it
			// sees one spurious wake.
			channel.park_value(&waiter, seen);
			assert_eq!(
				woken(&count),
				before + 1 + usize::from(parked),
				"a publish between judging and parking was lost (parked: {parked})"
			);
		}
	}

	/// Each publish waits for every reader to see the last, so the reader that saw it last
	/// is parking again just as the next lands, the window a lost wake hangs in. Readers
	/// keep their waiter across polls, as a task's [`Park`](crate::Park) does, and half of
	/// them poll through a [`Watch`](crate::Watch).
	#[test]
	fn racing_publishes_and_closes_wake_every_waiter() {
		const READERS: usize = 4;
		const STEPS: u32 = if cfg!(miri) { 1_000 } else { 20_000 };

		struct Unpark(std::thread::Thread);
		impl Wake for Unpark {
			fn wake(self: Arc<Self>) {
				self.0.unpark();
			}
		}

		/// Spin until `done` holds, failing once a wake was evidently lost.
		#[expect(
			clippy::disallowed_methods,
			clippy::disallowed_types,
			reason = "real threads hang on real time, which no kio clock moves"
		)]
		fn until(done: impl Fn() -> bool, what: &str) {
			let deadline = std::time::Instant::now() + Duration::from_secs(20);
			while !done() {
				assert!(std::time::Instant::now() < deadline, "{what} was never woken");
				std::thread::yield_now();
			}
		}

		let producer = Producer::new(0u32);
		let seen = Arc::new(AtomicUsize::new(0));
		let closed = Arc::new(AtomicUsize::new(0));
		for reader in 0..READERS {
			// Half re-poll through a watch, which parks without judging an unchanged value.
			let mut watch = (reader % 2 == 1).then(|| crate::Watch::new(producer.consume()));
			let consumer = producer.consume();
			let (seen, closed) = (seen.clone(), closed.clone());
			std::thread::spawn(move || {
				let waiter = Waiter::new(Waker::from(Arc::new(Unpark(std::thread::current()))));
				for target in 1..=STEPS {
					let reached = |v: &Ref<'_, u32>| if **v >= target { Poll::Ready(()) } else { Poll::Pending };
					let mut poll = || match &mut watch {
						Some(watch) => watch.poll(&waiter, reached).is_pending(),
						None => consumer.poll(&waiter, reached).is_pending(),
					};
					while poll() {
						std::thread::park();
					}
					seen.fetch_add(1, Ordering::SeqCst);
				}
				while consumer.poll_closed(&waiter).is_pending() {
					std::thread::park();
				}
				closed.fetch_add(1, Ordering::SeqCst);
			});
		}

		for value in 1..=STEPS {
			*producer.write().ok().expect("open") = value;
			let want = READERS * value as usize;
			until(|| seen.load(Ordering::SeqCst) == want, "a value waiter");
		}
		drop(producer);
		until(|| closed.load(Ordering::SeqCst) == READERS, "a closed waiter");
	}
}

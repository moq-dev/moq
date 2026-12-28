//! Spike for moq-dev/moq#13169: polls that return what they wait on instead of
//! registering it. Never merged, so hidden from the docs and exempt from semver.
//!
//! A poll here takes no waker. It returns [`Poll::Pending`] with a [`WaitToken`] naming
//! the target, the generation it judged, and a [`WaitKey`] the target can decide by
//! itself. Whoever drives the poll registers the token, once it knows it has to.
//!
//! The two halves are separable, and the benches time them apart:
//!
//! - *keys* let a writer wake only the waiters whose condition holds. [`Level::poll`] has
//!   them with today's `&Waiter`.
//! - *tokens* move the registration out of the poll. [`Level::token`] borrows its target,
//!   [`Level::token_erased`] owns it, as a token stored past the poll or gathered from
//!   targets of several types must.

use std::{fmt, sync::Arc, task::Context};

use crate::{
	Closed, Consumer, Producer, Queue, Ref, Waiter,
	channel::Channel,
	waiter::{Park as WaiterPark, WaiterList},
};

pub(crate) mod levels;
pub(crate) mod tickets;

/// [`std::task::Poll`], whose pending arm says what it waits on. A separate type, so the
/// `?` operator and `ready!` stop working on it: `Try` can't be implemented outside std.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Poll<T, W> {
	/// The value.
	Ready(T),
	/// What to wait on before polling again.
	Pending(W),
}

/// A condition the target can decide from its own [`Facts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaitKey {
	/// Anything published since the generation judged: an opaque predicate's key.
	Changed,
	/// A queue holds an item, or closed.
	NonEmpty,
	/// A queue has room, or closed.
	HasSpace,
	/// The level reached this, or the channel closed.
	AtLeast(u64),
	/// The target closed.
	Closed,
}

/// Everything about a target that a key may read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Facts {
	/// Moves on every publish.
	pub generation: u64,
	/// Items queued.
	pub len: usize,
	/// Whether another item fits.
	pub space: bool,
	/// The highest level published.
	pub level: u64,
	/// Closed for good.
	pub closed: bool,
}

impl WaitKey {
	/// Whether a waiter that judged generation `seen` has something to poll for.
	///
	/// Pure, so a model checker can ask it of every parked waiter after every step.
	pub fn met(self, seen: u64, facts: &Facts) -> bool {
		facts.closed
			|| match self {
				Self::Changed => facts.generation != seen,
				Self::NonEmpty => facts.len > 0,
				Self::HasSpace => facts.space,
				Self::AtLeast(level) => facts.level >= level,
				Self::Closed => false,
			}
	}
}

/// Something a token can wait on.
pub trait Target {
	/// Register `waiter` until `key` is met, waking it at once if it already is.
	///
	/// `held` is what the last registration of the same waiter returned, which lets a target
	/// skip its lock when it proves that registration still stands.
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, held: Option<Held>) -> Option<Held>;
}

/// A token's target, owned and of any type.
pub type Erased = Arc<dyn Target + Send + Sync>;

/// Proof of a registration by level: which bucket it joined, and that bucket's tag.
///
/// Keyed by the target's serial, never its address: a freed target's address comes back
/// for another, and skipping the registration there would lose its wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Held {
	target: u64,
	level: u64,
	tag: u64,
}

impl Held {
	/// Whether the registration still stands, given that the waiter still records its tag.
	///
	/// Its bucket drains only once the level is reached, and a level once reached stays so.
	#[inline]
	pub(crate) fn stands(&self, target: u64, level: u64, reached: u64, closed: bool) -> bool {
		self.target == target && self.level == level && reached < level && !closed
	}
}

impl<T: Target + ?Sized> Target for &T {
	#[inline]
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		(**self).park(key, seen, waiter, held)
	}
}

impl<T: Target + ?Sized> Target for Arc<T> {
	#[inline]
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		(**self).park(key, seen, waiter, held)
	}
}

/// What a pending poll waits on.
#[must_use = "a pending poll is never woken until its token is parked"]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WaitToken<T> {
	/// Where to register.
	pub target: T,
	/// The generation the poll judged.
	pub seen: u64,
	/// What to wait for.
	pub key: WaitKey,
}

/// One token, or several: a poll with two pending arms waits on both.
pub trait Wait {
	/// Register `waiter` on every token.
	fn park(&self, waiter: &Waiter, held: Option<Held>) -> Option<Held>;
}

impl<T: Target> Wait for WaitToken<T> {
	#[inline]
	fn park(&self, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		self.target.park(self.key, self.seen, waiter, held)
	}
}

impl<A: Wait, B: Wait> Wait for (A, B) {
	fn park(&self, waiter: &Waiter, held: Option<Held>) -> Option<Held> {
		// One slot is enough for the benches: the first arm keeps it.
		let held = self.0.park(waiter, held);
		self.1.park(waiter, None);
		held
	}
}

/// Drives a token poll from a [`Context`]: registers only once the whole poll is pending.
#[derive(Default)]
pub struct Park {
	park: WaiterPark,
	held: Option<Held>,
}

impl Park {
	/// Poll once, registering the token of a pending poll.
	pub fn poll<T, W: Wait>(&mut self, cx: &Context<'_>, f: impl FnOnce() -> Poll<T, W>) -> std::task::Poll<T> {
		match f() {
			Poll::Ready(value) => {
				// Nothing was registered this time, but an earlier pending poll may have been.
				self.park = WaiterPark::default();
				self.held = None;
				crate::coop::ready(value)
			}
			Poll::Pending(token) => {
				let held = &mut self.held;
				self.park.poll(cx, |waiter| {
					*held = token.park(waiter, *held);
					std::task::Poll::Pending
				})
			}
		}
	}
}

/// Register a pending token poll with a `&Waiter`, as every caller of today's API holds.
#[inline(always)]
pub(crate) fn park<T, W: Wait>(poll: Poll<T, W>, waiter: &Waiter) -> std::task::Poll<T> {
	match poll {
		Poll::Ready(value) => crate::coop::ready(value),
		Poll::Pending(token) => {
			token.park(waiter, None);
			std::task::Poll::Pending
		}
	}
}

/// Poll a channel with an opaque predicate, borrowing the target.
pub fn poll<'a, T, F, R>(
	consumer: &'a Consumer<T>,
	f: F,
) -> Poll<Result<R, Ref<'a, T>>, WaitToken<impl Target + use<'a, T, F, R>>>
where
	F: FnOnce(&Ref<'_, T>) -> std::task::Poll<R>,
{
	consumer.state.poll_token(f)
}

/// [`poll`], owning the target, as a token kept past the poll must: a refcount up and down
/// on every pending poll, on a line every handle of the channel shares.
pub fn poll_owned<'a, T, F, R>(
	consumer: &'a Consumer<T>,
	f: F,
) -> Poll<Result<R, Ref<'a, T>>, WaitToken<impl Target + use<T, F, R>>>
where
	F: FnOnce(&Ref<'_, T>) -> std::task::Poll<R>,
{
	match consumer.state.poll_token(f) {
		Poll::Ready(res) => Poll::Ready(res),
		Poll::Pending(token) => Poll::Pending(WaitToken {
			target: consumer.state.clone(),
			seen: token.seen,
			key: token.key,
		}),
	}
}

/// [`poll_owned`], erased too, as a set of tokens on targets of several types must be.
pub fn poll_erased<'a, T: Send + 'static, F, R>(
	consumer: &'a Consumer<T>,
	f: F,
) -> Poll<Result<R, Ref<'a, T>>, WaitToken<Erased>>
where
	F: FnOnce(&Ref<'_, T>) -> std::task::Poll<R>,
{
	match consumer.state.poll_token(f) {
		Poll::Ready(res) => Poll::Ready(res),
		Poll::Pending(token) => Poll::Pending(WaitToken {
			target: consumer.state.clone() as Erased,
			seen: token.seen,
			key: token.key,
		}),
	}
}

/// A channel whose waiters can name the level they need.
///
/// `level` projects the value to a number that a waiter compares with. The channel keeps
/// the highest one, so a level once reached stays reached.
pub fn producer<T>(value: T, level: fn(&T) -> u64) -> Producer<T> {
	Producer::from_channel(Channel::with_level(value, level))
}

/// Waits for a [`producer`]'s level, waking for no other write.
pub struct Level<T> {
	consumer: Consumer<T>,
	held: Option<Held>,
}

impl<T> Level<T> {
	/// Watch `consumer`, whose channel came from [`producer`].
	pub fn new(consumer: Consumer<T>) -> Self {
		Self { consumer, held: None }
	}

	/// Keys without tokens: poll for the level to reach `level` with today's `&Waiter`.
	#[inline]
	pub fn poll(&mut self, waiter: &Waiter, level: u64) -> std::task::Poll<Result<u64, Closed>> {
		match self.consumer.state.poll_level(level) {
			Poll::Ready(res) => crate::coop::ready(res),
			Poll::Pending(token) => {
				self.held = token.park(waiter, self.held);
				std::task::Poll::Pending
			}
		}
	}

	/// Keys and a borrowed token.
	#[inline]
	pub fn token<'a>(&'a self, level: u64) -> Poll<Result<u64, Closed>, WaitToken<impl Target + use<'a, T>>> {
		self.consumer.state.poll_level(level)
	}

	/// Keys and an owned, type-erased token.
	#[inline]
	pub fn token_erased(&self, level: u64) -> Poll<Result<u64, Closed>, WaitToken<Erased>>
	where
		T: Send + 'static,
	{
		match self.consumer.state.poll_level(level) {
			Poll::Ready(res) => Poll::Ready(res),
			Poll::Pending(token) => Poll::Pending(WaitToken {
				target: self.consumer.state.clone() as Erased,
				seen: token.seen,
				key: token.key,
			}),
		}
	}
}

/// The waiters of a channel that projects a level.
pub(crate) struct Keyed<T> {
	/// This channel's half of a [`Held`].
	serial: u64,
	level: fn(&T) -> u64,
	/// The highest level published. Stored under the value lock, before the drain.
	reached: std::sync::atomic::AtomicU64,
	levels: std::sync::Mutex<levels::Levels<WaiterList>>,
}

impl<T> Keyed<T> {
	pub fn new(value: &T, level: fn(&T) -> u64) -> Self {
		Self {
			serial: crate::waiter::serial(),
			reached: level(value).into(),
			level,
			levels: Default::default(),
		}
	}

	#[inline]
	pub fn reached(&self) -> u64 {
		self.reached.load(std::sync::atomic::Ordering::Acquire)
	}

	/// Record the level of `value`, from a writer holding its lock.
	pub fn publish(&self, value: &T) {
		// Never lowered: a waiter skips registering again while its level is unreached,
		// which only proves its entry is still there if no drain could have come and gone.
		self.reached
			.fetch_max((self.level)(value), std::sync::atomic::Ordering::Release);
	}

	fn levels(&self) -> std::sync::MutexGuard<'_, levels::Levels<WaiterList>> {
		self.levels.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Wake the waiters whose level is reached, or everyone once `closed`.
	pub fn wake(&self, closed: bool) {
		let mut met = smallvec::SmallVec::<[WaiterList; 1]>::new();
		let reached = if closed { u64::MAX } else { self.reached() };
		self.levels().drain(reached, |list| met.push(list));
		for list in &mut met {
			list.wake();
		}
	}

	#[inline]
	pub fn park(&self, level: u64, waiter: &Waiter, held: Option<Held>, closed: impl Fn() -> bool) -> Option<Held> {
		if let Some(held) = held
			&& waiter.holds(held.tag)
			&& held.stands(self.serial, level, self.reached(), closed())
		{
			return Some(held);
		}
		self.join(level, waiter, closed)
	}

	#[inline(never)]
	fn join(&self, level: u64, waiter: &Waiter, closed: impl Fn() -> bool) -> Option<Held> {
		let (tag, met) = {
			let mut levels = self.levels();
			let list = levels.join(level);
			list.register(waiter);
			// The drain takes this lock after the level or the close is stored, so either it
			// finds this entry or this sees what it drained for.
			(list.tag(), self.reached() >= level || closed())
		};
		if met {
			waiter.waker().wake_by_ref();
		}
		Some(Held {
			target: self.serial,
			level,
			tag,
		})
	}
}

/// A pop that wakes one waiter per item rather than all of them.
///
/// Predicates alone can't do that. Every parked pop waits for [`WaitKey::NonEmpty`], and
/// one push makes it true for all of them, so waking only some needs the queue to know
/// which it woke, and each of those to hand the wake on if it leaves without an item.
/// So this owns its queue, to reach it from `Drop`.
pub struct Pop<T> {
	queue: Queue<T>,
	ticket: Option<u64>,
}

impl<T> Pop<T> {
	/// Pop from `queue`.
	pub fn new(queue: Queue<T>) -> Self {
		Self { queue, ticket: None }
	}

	/// Pop an item, registering for one while the queue is empty.
	pub fn poll(&mut self, cx: &Context<'_>) -> std::task::Poll<Result<T, Closed>> {
		self.queue.poll_ticket(&mut self.ticket, cx.waker())
	}
}

impl<T> Drop for Pop<T> {
	fn drop(&mut self) {
		if let Some(ticket) = self.ticket.take() {
			self.queue.leave(ticket);
		}
	}
}

impl<T> fmt::Debug for Level<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Level")
			.field("held", &self.held)
			.finish_non_exhaustive()
	}
}

impl<T> fmt::Debug for Pop<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Pop")
			.field("ticket", &self.ticket)
			.finish_non_exhaustive()
	}
}

impl fmt::Debug for Park {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Park").field("held", &self.held).finish_non_exhaustive()
	}
}

#[cfg(test)]
mod test;

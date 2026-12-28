use std::{collections::VecDeque, fmt, task::Poll};

use std::task::Waker;

use smallvec::SmallVec;

use crate::{
	Closed,
	lock::Lock,
	token::{self, Facts, Held, Target, WaitKey, WaitToken, tickets::Tickets},
	waiter::{Waiter, WaiterList},
};

/// The push failed; the item is handed back.
#[non_exhaustive]
pub enum PushError<T> {
	/// The queue is at capacity. Only a bounded [`Queue`]'s `try_push` reports this.
	Full(T),
	/// The queue was closed; nothing will ever pop the item.
	Closed(T),
}

impl<T> PushError<T> {
	/// Recover the item that failed to push.
	pub fn into_inner(self) -> T {
		match self {
			Self::Full(item) | Self::Closed(item) => item,
		}
	}
}

// Manual, so the error is debuggable without requiring `T: Debug`.
impl<T> fmt::Debug for PushError<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Full(_) => f.debug_tuple("Full").finish_non_exhaustive(),
			Self::Closed(_) => f.debug_tuple("Closed").finish_non_exhaustive(),
		}
	}
}

impl<T> fmt::Display for PushError<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Full(_) => write!(f, "queue full"),
			Self::Closed(_) => write!(f, "queue closed"),
		}
	}
}

impl<T> std::error::Error for PushError<T> {}

#[derive(Debug)]
struct State<T> {
	queue: VecDeque<T>,
	/// `None` = unbounded.
	capacity: Option<usize>,
	closed: bool,
	/// Parked pops, woken by a push or close.
	waiters_pop: WaiterList,
	/// Parked pushes, woken by a pop or close. Always empty when unbounded.
	waiters_push: WaiterList,
	/// Parked [`token::Pop`]s, woken one per item.
	tickets: Tickets<Waker>,
}

/// Tickets woken by one change, to wake once the queue is unlocked.
type Woken = SmallVec<[Waker; 1]>;

fn wake_all(woken: Woken) {
	for waker in woken {
		// Honors an open `Hold`, as a list's wake does.
		crate::wake(waker);
	}
}

impl<T> State<T> {
	/// Wake a ticket for each item one hasn't been woken for, or all of them once closed.
	fn settle(&mut self) -> Woken {
		let mut woken = Woken::new();
		let items = if self.closed { usize::MAX } else { self.queue.len() };
		self.tickets.settle(items, |waker| woken.push(waker));
		woken
	}

	/// What a [`WaitKey`] may read.
	fn facts(&self) -> Facts {
		Facts {
			len: self.queue.len(),
			space: self.has_space(),
			closed: self.closed,
			..Facts::default()
		}
	}

	fn has_space(&self) -> bool {
		self.capacity.is_none_or(|capacity| self.queue.len() < capacity)
	}
}

/// A poll-native FIFO queue with waker notification.
///
/// Role-less like [`Shared`](crate::Shared): every clone can push, pop, or close,
/// and there is no liveness of its own: closure is explicit via
/// [`close`](Self::close), never implied by dropping handles. Bounded queues park
/// pushes at capacity ([`push`](Self::push), or
/// [`poll_push_with`](Self::poll_push_with)) or reject them
/// ([`try_push`](Self::try_push)); pops park while empty. After close, pops drain
/// what's queued before reporting [`Closed`].
///
/// An event wakes *every* waiter parked on the affected side (there is no
/// wake-one): with several handles racing to pop, one wins and the rest re-park.
#[derive(Debug)]
pub struct Queue<T> {
	state: Lock<State<T>>,
}

impl<T> Queue<T> {
	/// Create an unbounded queue: pushes never park or report full.
	pub fn new() -> Self {
		Self::with_capacity(None)
	}

	/// Create a bounded queue holding at most `capacity` items.
	///
	/// Panics if `capacity` is zero, which could never accept an item.
	pub fn bounded(capacity: usize) -> Self {
		assert!(capacity > 0, "a zero-capacity Queue could never accept an item");
		Self::with_capacity(Some(capacity))
	}

	fn with_capacity(capacity: Option<usize>) -> Self {
		Self {
			state: Lock::new(State {
				queue: VecDeque::new(),
				capacity,
				closed: false,
				waiters_pop: WaiterList::new(),
				waiters_push: WaiterList::new(),
				tickets: Tickets::default(),
			}),
		}
	}

	/// Push without waiting, or hand the item back when closed or (if bounded) full.
	pub fn try_push(&self, item: T) -> Result<(), PushError<T>> {
		let (mut waiters, woken) = {
			let mut state = self.state.lock();
			if state.closed {
				return Err(PushError::Closed(item));
			}
			if !state.has_space() {
				return Err(PushError::Full(item));
			}
			state.queue.push_back(item);
			(state.waiters_pop.take(), state.settle())
		};
		waiters.wake();
		wake_all(woken);
		Ok(())
	}

	/// Poll to push, building the item only once there is room for it.
	///
	/// The item comes from a closure so a pending poll costs nothing: nothing is
	/// built, nothing needs handing back, and the caller retries with a fresh
	/// closure. `make` runs with the queue lock held, so it must not touch this queue
	/// (or anything that does).
	///
	/// Registers `waiter` while full; a pop or close re-polls it.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_push_with<F: FnOnce() -> T>(&self, waiter: &Waiter, make: F) -> Poll<Result<(), Closed>> {
		token::park(self.push_token(make), waiter)
	}

	/// Push, or say what to wait for, registering nothing.
	#[inline(always)]
	fn push_token<F: FnOnce() -> T>(&self, make: F) -> token::Poll<Result<(), Closed>, WaitToken<Wake<'_, T>>> {
		let (mut waiters, woken) = {
			let mut state = self.state.lock();
			if state.closed {
				return token::Poll::Ready(Err(Closed));
			}
			if !state.has_space() {
				return token::Poll::Pending(self.token(WaitKey::HasSpace));
			}
			let item = make();
			state.queue.push_back(item);
			(state.waiters_pop.take(), state.settle())
		};
		waiters.wake();
		wake_all(woken);
		token::Poll::Ready(Ok(()))
	}

	/// Pop, or say what to wait for, registering nothing.
	#[inline(always)]
	pub(crate) fn pop_token(&self) -> token::Poll<Result<T, Closed>, WaitToken<Wake<'_, T>>> {
		match self.try_pop() {
			Ok(Some(item)) => token::Poll::Ready(Ok(item)),
			Ok(None) => token::Poll::Pending(self.token(WaitKey::NonEmpty)),
			Err(Closed) => token::Poll::Ready(Err(Closed)),
		}
	}

	fn token(&self, key: WaitKey) -> WaitToken<Wake<'_, T>> {
		// No generation: both keys are decided from the queue itself.
		WaitToken {
			target: Wake(self),
			seen: 0,
			key,
		}
	}

	/// Pop for the [`token::Pop`] holding `ticket`, waiting for an item of its own.
	pub(crate) fn poll_ticket(&self, ticket: &mut Option<u64>, waker: &Waker) -> Poll<Result<T, Closed>> {
		let (res, mut waiters, woken) = {
			let mut state = self.state.lock();
			if let Some(id) = ticket.take() {
				state.tickets.leave(id);
			}
			let (res, waiters) = match state.queue.pop_front() {
				Some(item) => (Ok(item), state.waiters_push.take()),
				None if state.closed => (Err(Closed), WaiterList::new()),
				None => {
					*ticket = Some(state.tickets.wait(waker.clone()));
					return Poll::Pending;
				}
			};
			// The rule still holds if this ticket was woken for the item it took. One polled
			// early took another's, which then finds nothing and waits again.
			(res, waiters, state.settle())
		};
		waiters.wake();
		wake_all(woken);
		crate::coop::ready(res)
	}

	/// Give up `ticket`, passing on the item it may have been woken for.
	pub(crate) fn leave(&self, ticket: u64) {
		let woken = {
			let mut state = self.state.lock();
			state.tickets.leave(ticket);
			state.settle()
		};
		wake_all(woken);
	}

	/// Push, waiting for room while a bounded queue is full.
	///
	/// Returns [`Closed`] if the queue closes first (or already was); the item is
	/// dropped in that case; use [`try_push`](Self::try_push) to get it back.
	pub async fn push(&self, item: T) -> Result<(), Closed> {
		let mut item = Some(item);
		// Capture the slot by `&mut` so the closure is `Unpin` regardless of `T`.
		let slot = &mut item;
		crate::wait(move |waiter| self.poll_push_with(waiter, || slot.take().expect("polled after completion"))).await
	}

	/// Pop without waiting.
	///
	/// `Ok(None)` means the queue is empty but still open. Queued items drain
	/// before closure is reported: [`Closed`] means empty *and* closed.
	pub fn try_pop(&self) -> Result<Option<T>, Closed> {
		let (item, mut waiters) = {
			let mut state = self.state.lock();
			match state.queue.pop_front() {
				Some(item) => (item, state.waiters_push.take()),
				None if state.closed => return Err(Closed),
				None => return Ok(None),
			}
		};
		waiters.wake();
		Ok(Some(item))
	}

	/// Pop, waiting for an item while the queue is empty.
	///
	/// Queued items drain before closure is reported, so [`Closed`] means empty
	/// *and* closed. A push or close wakes the waiter.
	#[kio_macros::wrapper]
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_pop(&self, waiter: &Waiter) -> Poll<Result<T, Closed>> {
		token::park(self.pop_token(), waiter)
	}

	/// Close the queue: pushes fail from here on, pops drain what's queued and then
	/// report [`Closed`]. Idempotent.
	pub fn close(&self) {
		let (mut waiters, woken) = {
			let mut state = self.state.lock();
			if state.closed {
				return;
			}
			state.closed = true;
			// Every waiter reacts to closure; wake both sides after unlocking.
			([state.waiters_pop.take(), state.waiters_push.take()], state.settle())
		};
		for list in &mut waiters {
			list.wake();
		}
		wake_all(woken);
	}

	/// Whether [`close`](Self::close) has been called. Items may still be queued.
	pub fn is_closed(&self) -> bool {
		self.state.lock().closed
	}

	/// Number of items currently queued.
	pub fn len(&self) -> usize {
		self.state.lock().queue.len()
	}

	/// Whether nothing is currently queued.
	pub fn is_empty(&self) -> bool {
		self.state.lock().queue.is_empty()
	}

	/// The capacity bound, or `None` when unbounded.
	pub fn capacity(&self) -> Option<usize> {
		self.state.lock().capacity
	}

	/// Returns `true` if both handles share the same underlying queue.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// A borrowed [`Queue`] as a token's target; see the channel's.
pub(crate) struct Wake<'a, T>(&'a Queue<T>);

impl<T> Target for Wake<'_, T> {
	#[inline(always)]
	fn park(&self, key: WaitKey, seen: u64, waiter: &Waiter, _: Option<Held>) -> Option<Held> {
		let met = {
			let mut state = self.0.state.lock();
			// Judged again: the poll let go of the lock, and a push since woke a list
			// without this waiter.
			let met = key.met(seen, &state.facts());
			if !met {
				let list = match key {
					WaitKey::NonEmpty => &mut state.waiters_pop,
					WaitKey::HasSpace => &mut state.waiters_push,
					WaitKey::Changed | WaitKey::AtLeast(..) | WaitKey::Closed => {
						unreachable!("a queue cannot decide {key:?}")
					}
				};
				waiter.register(list);
			}
			met
		};
		if met {
			waiter.waker().wake_by_ref();
		}
		None
	}
}

impl<T> Default for Queue<T> {
	fn default() -> Self {
		Self::new()
	}
}

impl<T> Clone for Queue<T> {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
		}
	}
}

#[cfg(test)]
mod test {
	use std::{
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
		task::{Wake, Waker},
	};

	use super::*;

	/// A waker that counts how many times it was woken (mirrors `tests.rs`).
	struct CountWaker(AtomicUsize);
	impl CountWaker {
		fn count(&self) -> usize {
			self.0.load(Ordering::SeqCst)
		}
	}
	impl Wake for CountWaker {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}
	fn counting() -> (Arc<CountWaker>, Waker) {
		let waker = Arc::new(CountWaker(AtomicUsize::new(0)));
		let w = Waker::from(waker.clone());
		(waker, w)
	}

	#[test]
	fn fifo_order() {
		let queue = Queue::new();
		queue.try_push(1).unwrap();
		queue.try_push(2).unwrap();
		queue.try_push(3).unwrap();

		assert_eq!(queue.try_pop().unwrap(), Some(1));
		assert_eq!(queue.try_pop().unwrap(), Some(2));
		assert_eq!(queue.try_pop().unwrap(), Some(3));
		assert_eq!(queue.try_pop().unwrap(), None, "empty but open");
	}

	#[test]
	fn bounded_rejects_when_full_and_returns_the_item() {
		let queue = Queue::bounded(1);
		queue.try_push(1).unwrap();

		match queue.try_push(2) {
			Err(PushError::Full(item)) => assert_eq!(item, 2),
			other => panic!("expected Full, got {other:?}"),
		}

		// Popping frees the slot.
		assert_eq!(queue.try_pop().unwrap(), Some(1));
		queue.try_push(2).unwrap();
	}

	#[test]
	fn closed_rejects_pushes_and_drains_pops() {
		let queue = Queue::new();
		queue.try_push(1).unwrap();
		queue.close();
		queue.close(); // idempotent

		match queue.try_push(2) {
			Err(PushError::Closed(item)) => assert_eq!(item, 2),
			other => panic!("expected Closed, got {other:?}"),
		}

		// The queued item drains before closure is reported.
		assert_eq!(queue.try_pop().unwrap(), Some(1));
		assert_eq!(queue.try_pop(), Err(Closed));

		let waiter = Waiter::noop();
		assert_eq!(queue.poll_pop(&waiter), Poll::Ready(Err(Closed)));
		assert_eq!(queue.poll_push_with(&waiter, || 3), Poll::Ready(Err(Closed)));
	}

	#[test]
	fn push_wakes_a_parked_pop() {
		let queue = Queue::new();
		let (waker, w) = counting();
		// One waiter across both polls, standing in for what a `Park` retains.
		let waiter = Waiter::new(w);

		assert!(queue.poll_pop(&waiter).is_pending());
		queue.try_push(7).unwrap();
		assert!(waker.count() >= 1, "push should wake the parked pop");
		assert_eq!(queue.poll_pop(&waiter), Poll::Ready(Ok(7)));
	}

	#[test]
	fn pop_wakes_a_parked_push_and_defers_the_item() {
		let queue = Queue::bounded(1);
		queue.try_push(1).unwrap();

		let (waker, w) = counting();
		let waiter = Waiter::new(w);

		// Full: the closure must not run, and the poll parks.
		let made = std::cell::Cell::new(false);
		assert!(
			queue
				.poll_push_with(&waiter, || {
					made.set(true);
					2
				})
				.is_pending()
		);
		assert!(!made.get(), "the item must not be built while full");

		// A pop frees the slot and wakes the parked push.
		assert_eq!(queue.try_pop().unwrap(), Some(1));
		assert!(waker.count() >= 1, "pop should wake the parked push");
		assert_eq!(queue.poll_push_with(&waiter, || 2), Poll::Ready(Ok(())));
		assert_eq!(queue.try_pop().unwrap(), Some(2));
	}

	#[test]
	fn close_wakes_both_sides() {
		let queue = Queue::<u32>::bounded(1);
		queue.try_push(1).unwrap();

		let (pop_waker, w1) = counting();
		let pop_waiter = Waiter::new(w1);
		// Park a pop on a second handle (the queued item is popped first).
		let popper = queue.clone();
		assert_eq!(popper.poll_pop(&pop_waiter), Poll::Ready(Ok(1)));
		assert!(popper.poll_pop(&pop_waiter).is_pending());

		// Refill so a push parks too.
		queue.try_push(2).unwrap();
		let (push_waker, w2) = counting();
		let push_waiter = Waiter::new(w2);
		assert!(queue.poll_push_with(&push_waiter, || 3).is_pending());

		queue.close();
		assert!(pop_waker.count() >= 1, "close should wake the parked pop");
		assert!(push_waker.count() >= 1, "close should wake the parked push");

		// The parked pop drains the remaining item; the push observes closure.
		assert_eq!(popper.poll_pop(&pop_waiter), Poll::Ready(Ok(2)));
		assert_eq!(popper.poll_pop(&pop_waiter), Poll::Ready(Err(Closed)));
		assert_eq!(queue.poll_push_with(&push_waiter, || 3), Poll::Ready(Err(Closed)));
	}

	#[test]
	#[should_panic(expected = "zero-capacity")]
	fn zero_capacity_panics() {
		let _ = Queue::<u32>::bounded(0);
	}

	#[tokio::test]
	async fn async_push_parks_until_popped() {
		let queue = Queue::bounded(1);
		queue.try_push(1u32).unwrap();

		let pusher = queue.clone();
		let task = tokio::spawn(async move { pusher.push(2).await });

		// Let the push park on the full queue before making room.
		tokio::task::yield_now().await;
		assert_eq!(queue.pop().await, Ok(1));

		task.await.unwrap().unwrap();
		assert_eq!(queue.pop().await, Ok(2));
	}

	#[tokio::test]
	async fn async_pop_parks_until_pushed() {
		let queue = Queue::new();
		let popper = queue.clone();
		let task = tokio::spawn(async move { popper.pop().await });

		tokio::task::yield_now().await;
		queue.try_push(9u32).unwrap();

		assert_eq!(task.await.unwrap(), Ok(9));
	}

	#[tokio::test]
	async fn async_ops_observe_close() {
		let queue = Queue::<u32>::bounded(1);
		queue.try_push(1).unwrap();

		let pusher = queue.clone();
		let push = tokio::spawn(async move { pusher.push(2).await });
		tokio::task::yield_now().await;
		queue.close();

		assert_eq!(push.await.unwrap(), Err(Closed));
		// Pops still drain the queued item before reporting closure.
		assert_eq!(queue.pop().await, Ok(1));
		assert_eq!(queue.pop().await, Err(Closed));
	}
}

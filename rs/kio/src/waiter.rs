use std::{
	fmt,
	future::Future,
	pin::Pin,
	sync::{
		Arc, OnceLock, Weak,
		atomic::{AtomicU32, AtomicU64, Ordering, fence},
	},
	task::{Context, Poll, Waker},
};

use smallvec::SmallVec;

/// Number of slots stored inline before spilling to the heap.
const INLINE_WAITERS: usize = 4;

/// Handle passed to poll functions for registering with [`WaiterList`]s.
///
/// Holds the task's [`Waker`] by value and, lazily, a shared `Arc<Waker>` that list
/// entries reference weakly. The `Arc` is allocated on the first [`Self::register`],
/// so a poll that resolves without ever parking never touches the heap. Its `Weak`s
/// go dead the moment the owning [`Waiter`] drops, which is how a [`WaiterList`]
/// reclaims slots with no explicit deregister.
///
/// A clone shares this identity: it wakes the same task, its registrations count as
/// the original's, and they all stay live until every clone drops.
pub struct Waiter {
	// The task waker. Cloning it is cheap (an atomic bump, no allocation).
	waker: Waker,

	// The shared handle downgraded into every list this waiter registers with. Created on the
	// first `register` (a poll that never parks never allocates it), then reused so multiple
	// lists in one poll share a single allocation whose `Weak`s die together when the waiter drops.
	shared: OnceLock<Arc<Waker>>,

	// The list tag each registration was made under, so registering on a list that
	// still holds this waiter is a no-op. Filled from the front, zero past the end,
	// and cleared all at once.
	parked: [AtomicU64; PARKED],

	// A bit by serial for each list registered on without a record, or whose record another
	// list took. Such a list may hold this waiter unrecorded, so registering there has to
	// look. Zero while every registration is recorded.
	lost: AtomicU32,

	// Made by [`Self::noop`]: nothing would ever see its wake, so it registers nothing and a
	// channel parks it nowhere.
	noop: bool,
}

/// Lists a waiter remembers being parked on.
const PARKED: usize = 16;

impl Waiter {
	/// Create a new waiter from an async [`Waker`].
	pub fn new(waker: Waker) -> Self {
		Self {
			waker,
			shared: OnceLock::new(),
			parked: Default::default(),
			lost: AtomicU32::new(0),
			noop: false,
		}
	}

	/// Create a no-op waiter that discards registrations.
	///
	/// A channel's value poll parks it nowhere, taking no waiter lock, so polling one only
	/// for the answer now costs no more than a read.
	pub fn noop() -> Self {
		Self {
			noop: true,
			..Self::new(Waker::noop().clone())
		}
	}

	/// Whether this is a [`noop`](Self::noop) waiter.
	#[inline]
	pub fn is_noop(&self) -> bool {
		self.noop
	}

	/// Register this waiter with a [`WaiterList`] for future notification.
	///
	/// Delegates to [`WaiterList::register`], a no-op while the list still holds it.
	/// Only 16 lists are remembered, dropped ones included. A waiter kept across polls
	/// past that may search a list for itself, so it is still never added twice.
	pub fn register(&self, list: &mut WaiterList) {
		list.register(self);
	}

	/// The underlying task [`Waker`].
	pub fn waker(&self) -> &Waker {
		&self.waker
	}

	/// A [`Context`] that wakes this waiter's task, for calling a foreign `poll_*` method.
	pub fn context(&self) -> Context<'_> {
		Context::from_waker(&self.waker)
	}

	/// The shared waker handle downgraded into lists, allocated on first use and cached so
	/// repeat registrations (across polls, or across lists in one poll) share one allocation.
	fn shared(&self) -> &Arc<Waker> {
		self.shared.get_or_init(|| Arc::new(self.waker.clone()))
	}

	/// Record a registration on `list`, or report one already there.
	///
	/// Returns whether the list needs an entry: false only when a record or its
	/// entries prove it still holds this waiter. A record of an older round of the
	/// same list is replaced, since the drain that ended that round took the entry with it.
	fn record(&self, list: &WaiterList) -> bool {
		let tag = list.tag;
		let serial = tag >> ROUND_BITS;
		for slot in &self.parked {
			let old = slot.load(Ordering::Relaxed);
			if old == tag {
				return false;
			}
			// A record of the same list in an older round is stale: the drain that ended
			// that round took the entry, and only this list's lock writes its serial.
			if old >> ROUND_BITS == serial {
				// Release, to carry what `search` released in this slot before.
				slot.store(tag, Ordering::Release);
				return true;
			}
			// The first empty slot ends the records. Claimed, not stored: another thread
			// registering this waiter on another list may be taking the same empty slot.
			if old == 0
				&& slot
					.compare_exchange(0, tag, Ordering::Relaxed, Ordering::Relaxed)
					.is_ok()
			{
				return true;
			}
		}
		self.record_lost(list)
	}

	/// [`record`](Self::record) with every slot taken by another list. Out of line, as is
	/// [`search`](Self::search), so neither costs a recorded list anything.
	#[cold]
	#[inline(never)]
	fn record_lost(&self, list: &WaiterList) -> bool {
		// Pairs with the release in `search`: a list whose record was taken finds its bit.
		fence(Ordering::Acquire);
		let bit = lost_bit(list.tag);
		self.lost.fetch_or(bit, Ordering::Relaxed) & bit == 0 || !self.search(list)
	}

	/// Whether `list` holds this waiter, for one with no record of it and no free slot. Takes
	/// over a slot, so the next registration there need not search.
	///
	/// Another thread may be here for another list. A race between the two can only lose a
	/// record, never invent one, and a lost one has its bit set.
	#[cold]
	#[inline(never)]
	fn search(&self, list: &WaiterList) -> bool {
		let slot = &self.parked[(list.tag >> ROUND_BITS) as usize % PARKED];
		let old = slot.load(Ordering::Relaxed);
		self.lost.fetch_or(lost_bit(old), Ordering::Relaxed);
		let _ = slot.compare_exchange(old, list.tag, Ordering::Release, Ordering::Relaxed);

		let shared = Arc::as_ptr(self.shared());
		list.entries.iter().any(|entry| std::ptr::eq(entry.as_ptr(), shared))
	}

	/// Whether a registration under `tag` is recorded, which proves the list carrying
	/// `tag` still holds this waiter. Zero, a list never registered on, matches nothing.
	#[inline]
	pub(crate) fn holds(&self, tag: u64) -> bool {
		if tag == 0 {
			return false;
		}
		for slot in &self.parked {
			let old = slot.load(Ordering::Relaxed);
			if old == tag {
				return true;
			}
			if old == 0 {
				return false;
			}
		}
		false
	}

	/// Whether every list holding this waiter is recorded, so registering it again
	/// needs no search.
	fn reusable(&self) -> bool {
		if self.lost.load(Ordering::Relaxed) == 0 {
			return true;
		}
		if self.shared.get().is_some_and(|shared| Arc::weak_count(shared) > 0) {
			return false;
		}
		// Every list let go, so every record is stale: start over.
		for slot in &self.parked {
			slot.store(0, Ordering::Relaxed);
		}
		self.lost.store(0, Ordering::Relaxed);
		true
	}

	/// Run one poll of this waiter's task, the way a driver's `poll` does.
	///
	/// A [`Tasks`](crate::Tasks) set this waiter polls, woken from inside `poll`
	/// (by time it advances, or a channel an earlier arm writes), holds its wake of
	/// the task until `poll` returns, and drops it if `poll` polled the set since.
	/// Otherwise the executor polls the task again for a wake its own poll took.
	///
	/// Use it around a task's outermost poll. Batches nest: a child task polled
	/// inside may open its own, and a wake of this waiter's sets from inside the
	/// child's batch is still held for this one.
	pub fn batch<R>(&self, poll: impl FnOnce() -> R) -> R {
		crate::task::Polling::run(&self.waker, poll)
	}

	/// Poll a foreign [`Future`] against this waiter, so it re-wakes the enclosing
	/// `poll_*` step when it is ready.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_future<F: Future + ?Sized>(&self, future: Pin<&mut F>) -> Poll<F::Output> {
		match future.poll(&mut self.context()) {
			Poll::Ready(value) => crate::coop::ready(value),
			Poll::Pending => Poll::Pending,
		}
	}
}

impl Clone for Waiter {
	fn clone(&self) -> Self {
		// Force the shared Arc into existence so both handles point at one
		// allocation; a lazily separate Arc would give the clone its own (shorter)
		// registration lifetime, silently killing registrations when it drops.
		let shared = self.shared().clone();
		Self {
			waker: self.waker.clone(),
			shared: OnceLock::from(shared),
			// Acquire, so the bit of a record taken before this is copied below.
			parked: std::array::from_fn(|i| AtomicU64::new(self.parked[i].load(Ordering::Acquire))),
			lost: AtomicU32::new(self.lost.load(Ordering::Relaxed)),
			noop: self.noop,
		}
	}
}

/// A list of weak wakers waiting for notification.
///
/// Slots live inline (up to `INLINE_WAITERS`) and only spill to the heap
/// for unusually high concurrency. A rotating cursor amortizes garbage
/// collection across many `register` calls so the list doesn't grow
/// unboundedly while keeping per-call cost O(1).
pub struct WaiterList {
	entries: SmallVec<[Weak<Waker>; INLINE_WAITERS]>,
	/// Rotating cursor for opportunistic GC on `register`.
	cursor: usize,
	/// A serial unique to this list in the high bits and a drain count in the low
	/// [`ROUND_BITS`], so an unchanged tag proves an entry made under it is still
	/// here. Zero until the first registration.
	tag: u64,
}

/// Low bits of a list tag that count drains. A wrap takes a fresh serial instead,
/// so no tag is ever reused.
const ROUND_BITS: u32 = 16;

/// The bit of [`Waiter::lost`] for the list carrying `tag`.
fn lost_bit(tag: u64) -> u32 {
	1 << ((tag >> ROUND_BITS) as u32 % u32::BITS)
}

/// A serial for a list tag, unique for the life of the process. Handed out in
/// per-thread blocks so lists created on many threads don't share a cache line.
pub(crate) fn serial() -> u64 {
	use std::cell::Cell;

	const BLOCK: u64 = 1024;
	static NEXT: AtomicU64 = AtomicU64::new(1);
	thread_local! {
		static RANGE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
	}

	RANGE.with(|range| {
		let (mut next, mut end) = range.get();
		if next == end {
			next = NEXT.fetch_add(BLOCK, Ordering::Relaxed);
			end = next + BLOCK;
			assert!(end < 1 << (64 - ROUND_BITS), "waiter list serials exhausted");
		}
		range.set((next + 1, end));
		next << ROUND_BITS
	})
}

impl WaiterList {
	/// Create an empty list, allocating nothing until the first [`register`](Self::register).
	pub fn new() -> Self {
		Self {
			entries: SmallVec::new(),
			cursor: 0,
			tag: 0,
		}
	}

	/// Register a waiter, a no-op while this list still holds it, or for a
	/// [`Waiter::noop`].
	///
	/// The list's tag changes on every drain and the waiter records the tag it
	/// joined under, so a matching record proves the entry is still here and a
	/// waiter kept across polls re-registers for free. One out of records searches
	/// the entries instead, so it is never added twice.
	///
	/// Each call probes at most two slots at the rotating cursor and reuses
	/// a dead one in place. The cursor advances on each live probe so the
	/// window covers the list over time. A list about to grow sweeps every
	/// dead slot first.
	pub fn register(&mut self, waiter: &Waiter) {
		// Registering would only allocate a handle nothing can wake, leaving a dead slot once it drops.
		if waiter.noop {
			return;
		}
		if self.tag == 0 {
			self.tag = serial();
		}
		if !waiter.record(self) {
			return;
		}

		let new_weak = Arc::downgrade(waiter.shared());

		for _ in 0..self.entries.len().min(2) {
			if self.entries[self.cursor].strong_count() == 0 {
				// Reuse the dead slot in place. Each Waiter owns a
				// unique Arc<Waker>, so strong_count == 0 uniquely
				// identifies a slot whose owner has been dropped.
				// No will_wake / pointer comparison needed.
				self.entries[self.cursor] = new_weak;
				return;
			}
			self.cursor = (self.cursor + 1) % self.entries.len();
		}

		if self.entries.len() == self.entries.capacity() {
			// Probing alone loses to a list that many live waiters keep re-registering on
			// and nothing wakes: each retired waiter leaves a dead slot the probe window
			// rarely lands on, so the list grows for as long as it lives.
			self.entries.retain(|entry| entry.strong_count() > 0);
			// Leave at least half free, so each sweep is paid for by the pushes before it.
			self.entries.reserve(self.entries.len());
			self.cursor = 0;
		}
		self.entries.push(new_weak);
	}

	/// The tag a registration records right now. It changes on every drain, so a waiter
	/// that [holds](Waiter::holds) it is still here.
	#[inline]
	pub(crate) fn tag(&self) -> u64 {
		self.tag
	}

	/// Start a new round, so no record of an entry made in the last one matches.
	fn drained(&mut self) {
		self.cursor = 0;
		if self.tag == 0 || self.entries.is_empty() {
			// No serial yet (a `take` snapshot, say) or no entry: no record can match
			// the current tag, and a zero tag must stay zero to draw a fresh serial.
			return;
		}
		self.tag += 1;
		if self.tag & ((1 << ROUND_BITS) - 1) == 0 {
			// The round wrapped: take a fresh serial rather than reuse a tag.
			self.tag = 0;
		}
	}

	/// Drain all entries into a new [`WaiterList`], leaving this one empty.
	pub fn take(&mut self) -> Self {
		self.drained();
		Self {
			entries: std::mem::take(&mut self.entries),
			cursor: 0,
			tag: 0,
		}
	}

	/// Whether no live waiter remains, so a list kept in a map can be dropped. Walks the
	/// list until it finds a live one.
	pub fn is_empty(&self) -> bool {
		self.entries.iter().all(|entry| entry.strong_count() == 0)
	}

	/// Drop every entry without waking it.
	pub(crate) fn clear(&mut self) {
		self.drained();
		self.entries.clear();
	}

	/// Wake all live waiters, draining the list. Under a [`Hold`], the wakes wait for it.
	pub fn wake(&mut self) {
		self.drained();
		let held = HELD
			.try_with(|held| {
				let mut held = held.borrow_mut();
				if held.depth > 0 {
					held.wakers.extend(self.entries.drain(..));
				}
				held.depth > 0
			})
			.unwrap_or(false);
		if held {
			return;
		}
		for waker in self.entries.drain(..).filter_map(|w| w.upgrade()) {
			waker.wake_by_ref();
		}
	}
}

/// The wakes this thread holds back, and how many [`Hold`]s are open.
struct Held {
	depth: usize,
	wakers: SmallVec<[Weak<Waker>; 1]>,
	// Wakes made by [`wake`], which owns its waker rather than a list's registration.
	owned: SmallVec<[Waker; 1]>,
}

thread_local! {
	static HELD: std::cell::RefCell<Held> = const {
		std::cell::RefCell::new(Held {
			depth: 0,
			wakers: SmallVec::new_const(),
			owned: SmallVec::new_const(),
		})
	};
}

/// Wake `waker` now, or under a [`Hold`] once the outermost one drops, as a
/// [`WaiterList`] does: for a single waker kept outside a list.
pub fn wake(waker: Waker) {
	let mut waker = Some(waker);
	let _ = HELD.try_with(|held| {
		let mut held = held.borrow_mut();
		if held.depth > 0 {
			held.owned.extend(waker.take());
		}
	});
	if let Some(waker) = waker {
		waker.wake();
	}
}

/// Holds back every wake this thread makes through a [`WaiterList`] until it drops.
///
/// A waker may poll its task inline, and that task may take a lock its waker is still
/// holding. Open a hold before taking the locks, so their guards drop first and the
/// held wakes go out once nothing is locked. Holds nest: the outermost delivers.
#[must_use = "wakes are held back only while the hold lives"]
pub struct Hold {
	// Thread-bound: it counts on this thread's held wakes.
	_thread: std::marker::PhantomData<*const ()>,
}

/// Hold back this thread's wakes until the returned [`Hold`] drops.
pub fn hold() -> Hold {
	// Outside a thread-local's destructor at least, where nothing is held.
	let _ = HELD.try_with(|held| held.borrow_mut().depth += 1);
	Hold {
		_thread: std::marker::PhantomData,
	}
}

impl Drop for Hold {
	fn drop(&mut self) {
		let (wakers, owned) = HELD
			.try_with(|held| {
				let mut held = held.borrow_mut();
				held.depth = held.depth.saturating_sub(1);
				match held.depth {
					0 => (std::mem::take(&mut held.wakers), std::mem::take(&mut held.owned)),
					_ => Default::default(),
				}
			})
			.unwrap_or_default();
		// Outside the borrow: a waker may poll inline and open a hold of its own.
		for waker in wakers.into_iter().filter_map(|w| w.upgrade()) {
			waker.wake_by_ref();
		}
		for waker in owned {
			waker.wake();
		}
	}
}

impl Default for WaiterList {
	fn default() -> Self {
		Self::new()
	}
}

impl fmt::Debug for WaiterList {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("WaiterList").field("len", &self.entries.len()).finish()
	}
}

/// Holds a parked [`Waiter`] between polls, so the registrations it made outlive the
/// poll that made them.
///
/// A [`WaiterList`] keeps only a `Weak`, so a waiter built inside a poll dies the
/// moment that poll returns, taking its registrations with it. Whoever drives kio's
/// `poll_*` methods from a [`Context`]-based poll (a `Future`, or a `poll_*` trait
/// method) embeds one `Park` per logical operation and calls [`poll`](Self::poll):
///
/// ```
/// # use std::task::{Context, Poll};
/// # use kio::{Park, Waiter};
/// # struct State;
/// # impl State {
/// #     fn poll_step(&mut self, _: &Waiter) -> Poll<()> { Poll::Pending }
/// # }
/// # struct Driver { park: Park, state: State }
/// # impl Driver {
/// fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
///     self.park.poll(cx, |waiter| self.state.poll_step(waiter))
/// }
/// # }
/// ```
///
/// Keep the park in a field separate from the state the closure polls.
///
/// `Clone` yields an *empty* park: an in-progress registration belongs to the handle
/// that parked it, so a cloned handle starts idle. This is what lets a containing
/// type stay `Clone`.
#[derive(Default)]
pub struct Park(Option<Waiter>);

impl Park {
	/// Create a park already holding `waiter`, for the rarer case where one exists
	/// before the first poll (a `poll_*` method stashing the waiter its caller passed
	/// in, say). Use [`Default`] for an empty park.
	pub fn new(waiter: Waiter) -> Self {
		Self(Some(waiter))
	}

	/// Poll with a waiter, retaining it on [`Poll::Pending`] and releasing it on [`Poll::Ready`].
	///
	/// The held waiter is reused when it would wake the same task, so a steady-state
	/// park allocates nothing even when one list woke it and others still hold it:
	/// registering again on those is a no-op (see [`WaiterList::register`]). It is
	/// retired for a fresh one when the task changed, or when it parked on more lists
	/// than it can record while some still hold it, since re-registering there would
	/// search each list for it.
	///
	/// A reused waiter keeps the registrations its next poll does not renew, so a
	/// list it has moved on from may wake it once more, spuriously.
	pub fn poll<T>(&mut self, cx: &Context<'_>, f: impl FnOnce(&Waiter) -> Poll<T>) -> Poll<T> {
		let result = f(self.prepare(cx));
		if result.is_ready() {
			self.0 = None;
		}
		result
	}

	/// Hold a waiter until the park is dropped or the waiter is replaced.
	#[deprecated(note = "use Park::poll")]
	pub fn hold(&mut self, cx: &Context<'_>) -> &Waiter {
		self.prepare(cx)
	}

	fn prepare(&mut self, cx: &Context<'_>) -> &Waiter {
		let reuse = self
			.0
			.as_ref()
			.is_some_and(|waiter| cx.waker().will_wake(&waiter.waker) && waiter.reusable());
		if !reuse {
			// The outgoing waiter drops here, killing its registrations so the lists
			// can reclaim those slots.
			self.0 = Some(Waiter::new(cx.waker().clone()));
		}
		self.0.as_ref().unwrap()
	}
}

impl Clone for Park {
	fn clone(&self) -> Self {
		Self(None)
	}
}

impl fmt::Debug for Park {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Park").field("parked", &self.0.is_some()).finish()
	}
}

/// Create a [`Future`] from a poll function that receives a [`Waiter`].
///
/// The waiter is kept alive between polls so its registration in a
/// [`WaiterList`] remains valid until the next poll replaces it.
pub fn wait<F, R>(poll: F) -> impl Future<Output = R>
where
	F: FnMut(&Waiter) -> Poll<R> + Unpin,
{
	crate::Pending::new(poll)
}

#[cfg(test)]
mod test;

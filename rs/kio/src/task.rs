//! A set of poll-driven tasks with per-task wakeups.
//!
//! The poll-native `FuturesUnordered`: the owner polls the set, each task owns
//! a waker that marks it ready and wakes the owner, so a wakeup re-polls only
//! the task it was aimed at (plus any newly pushed ones). A driver serving
//! hundreds of children steps one machine per event, not all of them.
//!
//! A task is any [`Task`] resolving to `()`: a plain poll closure (the same
//! `FnMut(&Waiter) -> Poll<()>` shape [`wait`](crate::wait) takes, state in the
//! captures) or a named machine implementing the trait directly. `Send` is
//! purely inferred either way: a [`Tasks`] of `Send` tasks is `Send` and drives
//! from any thread, one capturing an `Rc` is not and drives locally, and the
//! same code compiles either way. One set holds one task type, which one
//! construction site provides naturally; a set that must mix shapes boxes them
//! (`Box<dyn FnMut(&Waiter) -> Poll<()>>`, adding `+ Send` only if it crosses
//! threads), and a future adapts with one line:
//!
//! ```
//! let mut tasks = kio::Tasks::new();
//! let mut fut = Box::pin(async { /* .. */ });
//! tasks.push(move |waiter: &kio::Waiter| waiter.poll_future(fut.as_mut()));
//! ```
//!
//! Dropping the set cancels every remaining task.
//!
//! # Design
//!
//! Wakes land in a chunked atomic bitset rather than a queue (the approach
//! [unicycle](https://github.com/udoprog/unicycle) proved out against
//! `FuturesUnordered`'s intrusive list): a wake is one `fetch_or`, and
//! inherently deduplicated since setting a set bit is a no-op. Only a burst's
//! first wake takes a lock, to wake whoever polls the set. Each poll
//! snapshots the woken words with `swap(0)` before running anything, so a task
//! woken mid-pass lands in the next pass instead of spinning this one. Because
//! tasks are closures, not pinned futures, a slot's identity is stable and its
//! [`Waker`] is minted once and reused across occupants: the per-task allocation `FuturesUnordered`
//! pays per future (and futures-buffered removes with an unsafe arena) is a
//! per-slot cost here, amortized to zero in a long-lived set. An owner that
//! wakes its own tasks mid-poll (a driver advancing its clock) runs that poll in
//! [`Waiter::batch`], so the set's wake of the owner is not a second poll. Safe Rust
//! throughout.
//!
//! The bitset is indexed so a poll visits only woken words, not every word the
//! set ever grew: a word's first bit also marks it in its chunk's summary, and a
//! chunk's first marked word also marks bit `chunk % 64` of one word shared by
//! the whole set. A poll with nothing woken is then one `swap`, however many
//! slots a past burst left behind. Up to 64 chunks (65,536 slots) the top word
//! is exact; past that a bit stands for every 64th chunk, one `swap` each.

use std::{
	cell::RefCell,
	num::NonZeroUsize,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	task::{Context, Poll, Wake, Waker},
};

use crate::waiter::{Park, Waiter};

/// Wake-bits per chunk word and words per chunk: one chunk covers 1024 slots.
const WORD_BITS: usize = 64;
const CHUNK_WORDS: usize = 16;
const CHUNK_SLOTS: usize = WORD_BITS * CHUNK_WORDS;

/// One fixed block of the wake bitset. Chunks never move or grow, so a waker
/// can hold its chunk directly and set its bit without any lock.
struct Chunk {
	words: [AtomicU64; CHUNK_WORDS],
	/// Bit `w` is set once word `w` went nonzero and stays set until a poll
	/// takes the word, so a poll swaps only the words that hold wakes.
	summary: AtomicU64,
}

impl Chunk {
	fn new() -> Arc<Self> {
		Arc::new(Self {
			words: std::array::from_fn(|_| AtomicU64::new(0)),
			summary: AtomicU64::new(0),
		})
	}
}

/// A set of [`Task`]s polled by their owner with per-task granularity.
///
/// [`poll`](Self::poll) drives the tasks that are new or woken and reports
/// `Ready` when the set is empty; [`push`](Self::push) wakes the owner, so a
/// task added between polls gets started. Dropping the set cancels every
/// remaining task.
pub struct Tasks<T> {
	/// Slab of tasks; `None` slots are free and listed in `free`.
	children: Vec<Option<Occupant<T>>>,
	/// Per-slot wakers, parallel to `children`. A slot's bit position never
	/// changes, so its waker is created once and reused by every occupant.
	wakers: Vec<Waker>,
	/// The wake bitset, chunked so it grows without moving: slot `i` is bit
	/// `i % 64` of word `(i % 1024) / 64` in chunk `i / 1024`.
	chunks: Vec<Arc<Chunk>>,
	free: Vec<usize>,
	len: usize,
	shared: Arc<Shared>,
	/// The readiness snapshot each poll dispatches from: the woken words as
	/// `(word index, bits)` in ascending word order, taken before any task runs
	/// so a mid-pass wake lands in the next pass wherever its slot sits.
	/// Retained so steady-state polls don't allocate.
	scratch: Vec<(usize, u64)>,
	/// The slot that leads the next readiness snapshot, rotated after every
	/// nonempty pass so wake-all resources cannot favor low-numbered tasks.
	next: usize,
	/// Stamped on each occupant, so a [`TaskKey`] outliving its task names nothing.
	generation: u64,
	/// Parallel to `children`.
	#[cfg(feature = "sim")]
	sim: Vec<Sim>,
}

/// Names a task [`insert`](Tasks::insert)ed into a set, until it finishes or is
/// [`remove`](Tasks::remove)d. A key to a task that is gone never names the
/// task reusing its slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskKey {
	index: usize,
	generation: u64,
}

/// A slot's current task and its retained kio registrations.
struct Occupant<T> {
	task: T,
	park: Park,
	generation: u64,
}

/// What the simulator keeps for a slot's occupant, apart from the slab so a push in a
/// build with `sim` stays cheap.
#[cfg(feature = "sim")]
struct Sim {
	/// Where it was pushed, to blame it for a lost wakeup.
	location: &'static std::panic::Location<'static>,
}

/// Waker state shared with every slot; deliberately `T`-free so the wakers
/// stay `Send + Sync` even when the tasks themselves are not.
struct Shared {
	/// Orders the held wakes of a batch so it coalesces each set's, unique within the process.
	id: u64,
	/// The waker of whoever polls the set, re-registered on every poll.
	parent: Mutex<Option<Waker>>,
	/// Set by the first wake since the last poll began, so a burst of wakes
	/// costs one parent wake, not one each.
	pending: AtomicBool,
	/// The chunks with a marked summary: bit `c % 64` for chunk `c`. The top
	/// level of the wake index, so a poll skips the chunks nothing woke.
	ready: AtomicU64,
}

impl Shared {
	fn wake_parent(self: &Arc<Self>) {
		if self.pending.swap(true, Ordering::AcqRel) {
			return;
		}
		let parent = self.parent.lock().unwrap().clone();
		if let Some(waker) = parent
			&& !Polling::hold(&waker, self)
		{
			waker.wake();
		}
	}

	/// Deliver a wake [`Polling::hold`] kept back, unless the set was polled since.
	fn release(&self) {
		// The held wake set `true` on this thread, so `false` means a pass cleared it since.
		// That pass took the wake's bit, or ran before the wake's level was marked above
		// it, and the waker marking that level then saw `false` and woke the parent itself.
		if !self.pending.load(Ordering::Acquire) {
			return;
		}
		let parent = self.parent.lock().unwrap().clone();
		if let Some(waker) = parent {
			waker.wake();
		}
	}
}

std::thread_local! {
	static POLLING: Polling = const { Polling { open: RefCell::new(Vec::new()), held: RefCell::new(Vec::new()) } };
}

/// A waker's identity: its data pointer, the task it wakes.
///
/// Not the vtable pointer [`Waker::will_wake`] also compares: a vtable is a promoted
/// constant with no unique address, so a clone of an `Arc`-backed waker may carry a
/// different one than the original (Miri varies it on purpose), and a batch would
/// miss its own task's wakes. A foreign waker sharing a batch's data pointer only
/// has its wake held until that batch returns.
type Identity = *const ();

fn identity(waker: &Waker) -> Identity {
	waker.data()
}

/// The [`Waiter::batch`]es running on this thread, and the wakes held for them.
///
/// A set woken from inside its owner's poll (by time that poll advanced, say)
/// would wake a task that is already running, and the executor would poll it
/// again for nothing once the set's own poll, later in the same pass, took the
/// wake. So the wake is held until the batch returns, then delivered only if the
/// set is still pending. A wake from another thread is never held: it cannot
/// know where the owner's poll is.
///
/// Batches nest: a task polled inside its executor's batch may open its own. A
/// wake is held by the innermost open batch it names, so a task's batch does not
/// let its wakes of the executor's set through.
pub(crate) struct Polling {
	/// The open batches' wakers, innermost last.
	open: RefCell<Vec<Identity>>,
	/// Held wakes, each with the batch holding it. A batch owns the entries past
	/// the length it found on entry that name it; the others belong to a batch
	/// around it.
	held: RefCell<Vec<(Identity, Arc<Shared>)>>,
}

impl Polling {
	/// Run `poll` as the task `waker` wakes, delivering the wakes it held when it returns.
	pub(crate) fn run<R>(waker: &Waker, poll: impl FnOnce() -> R) -> R {
		struct Scope {
			identity: Identity,
			start: usize,
		}
		impl Drop for Scope {
			fn drop(&mut self) {
				let mut mine = Vec::new();
				POLLING.with(|polling| {
					polling.open.borrow_mut().pop();
					let mut held = polling.held.borrow_mut();
					mine.extend(
						held.extract_if(self.start.., |(identity, _)| *identity == self.identity)
							.map(|(_, shared)| shared),
					);
				});
				// Keep holding O(1), then coalesce the same set's wakes across passes.
				mine.sort_unstable_by_key(|shared| shared.id);
				mine.dedup_by(|a, b| Arc::ptr_eq(a, b));
				// Outside the borrow: a waker may poll inline and open a batch of its own.
				for shared in mine {
					shared.release();
				}
			}
		}

		// Delivered on unwind too, so a panicking poll loses no wakeup. Polled from a
		// thread-local's destructor after the scope is gone, nothing is held at all.
		let identity = identity(waker);
		let _scope = POLLING
			.try_with(|polling| {
				polling.open.borrow_mut().push(identity);
				Scope {
					identity,
					start: polling.held.borrow().len(),
				}
			})
			.ok();
		poll()
	}

	/// Keep back a wake of `parent` when a batch open on this thread runs as it.
	///
	/// A wake from a thread-local's destructor may run after the scope is gone; it
	/// is delivered.
	fn hold(parent: &Waker, shared: &Arc<Shared>) -> bool {
		POLLING
			.try_with(|polling| {
				let identity = identity(parent);
				if !polling.open.borrow().contains(&identity) {
					return false;
				}
				polling.held.borrow_mut().push((identity, shared.clone()));
				true
			})
			.unwrap_or(false)
	}
}

/// The per-slot waker: sets the slot's wake bit and nudges the owner.
///
/// One lives per slot the set ever grew, so it keeps only the slot index and
/// derives its bits from that.
struct SlotWaker {
	chunk: Arc<Chunk>,
	slot: usize,
	shared: Arc<Shared>,
}

impl Wake for SlotWaker {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		#[cfg(feature = "sim")]
		crate::clock::sim::event();
		// An already-set bit means the slot is queued for the next pass and the
		// owner was already nudged: a burst of wakes is one bit and one nudge.
		let index = (self.slot % CHUNK_SLOTS) / WORD_BITS;
		let bit = 1 << (self.slot % WORD_BITS);
		let word = self.chunk.words[index].fetch_or(bit, Ordering::AcqRel);
		if word & bit != 0 {
			return;
		}
		// Only the wake that makes a level nonzero marks the level above. A poll
		// clears each level before taking the one below it, so a later wake into a
		// still-nonzero level is either taken by that poll or covered by the mark
		// the level's first wake left (or is about to leave) for the next one.
		if word == 0 && self.chunk.summary.fetch_or(1 << index, Ordering::AcqRel) == 0 {
			let chunk = self.slot / CHUNK_SLOTS;
			self.shared.ready.fetch_or(1 << (chunk % WORD_BITS), Ordering::AcqRel);
		}
		self.shared.wake_parent();
	}
}

impl<T> Tasks<T> {
	/// Whether a child or push has woken this set since its last poll.
	pub fn is_woken(&self) -> bool {
		self.shared.pending.load(Ordering::Acquire)
	}

	/// Create an empty set.
	pub fn new() -> Self {
		Self {
			children: Vec::new(),
			wakers: Vec::new(),
			chunks: Vec::new(),
			free: Vec::new(),
			len: 0,
			shared: Arc::new(Shared {
				id: {
					static NEXT: AtomicU64 = AtomicU64::new(0);
					NEXT.fetch_add(1, Ordering::Relaxed)
				},
				parent: Mutex::new(None),
				pending: AtomicBool::new(false),
				ready: AtomicU64::new(0),
			}),
			scratch: Vec::new(),
			next: 0,
			generation: 0,
			#[cfg(feature = "sim")]
			sim: Vec::new(),
		}
	}

	/// The number of tasks still running.
	pub fn len(&self) -> usize {
		self.len
	}

	/// Whether no tasks are running.
	pub fn is_empty(&self) -> bool {
		self.len == 0
	}

	/// The tasks still running, in no particular order.
	pub fn iter(&self) -> impl Iterator<Item = &T> {
		self.children.iter().flatten().map(|occupant| &occupant.task)
	}

	/// Add a task, queued for its first poll.
	///
	/// Wakes the owner, so a task pushed between polls (from another arm of the
	/// owner's own poll, say) still gets started.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn push(&mut self, task: T) {
		self.insert(task);
	}

	/// Add a task like [`push`](Self::push), returning the key that
	/// [`remove`](Self::remove)s it before it finishes.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn insert(&mut self, task: T) -> TaskKey {
		let index = match self.free.pop() {
			Some(index) => index,
			None => {
				let index = self.children.len();
				// Many sets only ever hold one long-lived task, and a slot never frees its
				// room, so the first is sized exactly rather than to `Vec`'s minimum of four.
				// A set that reaches two grows its slot and waker vectors one extra time, once.
				if index == 0 {
					self.children.reserve_exact(1);
					self.wakers.reserve_exact(1);
					self.chunks.reserve_exact(1);
				}
				if index.is_multiple_of(CHUNK_SLOTS) {
					self.chunks.push(Chunk::new());
				}
				self.children.push(None);
				self.wakers.push(Waker::from(Arc::new(SlotWaker {
					chunk: self.chunks[index / CHUNK_SLOTS].clone(),
					slot: index,
					shared: self.shared.clone(),
				})));
				index
			}
		};
		self.generation += 1;
		self.children[index] = Some(Occupant {
			task,
			park: Park::default(),
			generation: self.generation,
		});
		#[cfg(feature = "sim")]
		{
			let sim = Sim {
				location: std::panic::Location::caller(),
			};
			match self.sim.get_mut(index) {
				Some(slot) => *slot = sim,
				None => self.sim.push(sim),
			}
		}
		self.len += 1;
		// Queue the first poll exactly the way any wake would.
		self.wakers[index].wake_by_ref();
		TaskKey {
			index,
			generation: self.generation,
		}
	}

	/// Take a task out of the set before it finishes, cancelling it there.
	///
	/// `None` when the task already finished or was removed.
	pub fn remove(&mut self, key: TaskKey) -> Option<T> {
		let slot = self.children.get_mut(key.index)?;
		if slot.as_ref()?.generation != key.generation {
			return None;
		}
		let occupant = slot.take()?;
		// A wake bit left set costs the slot's next occupant one spurious poll at most.
		self.free.push(key.index);
		self.len -= 1;
		Some(occupant.task)
	}
}

/// A computation polled with a [`Waiter`] until it resolves.
///
/// Implementors register the [`Waiter`] with the channels they read. Every
/// `FnMut(&Waiter) -> Poll<R>` closure implements it, so state can live in the
/// captures; implement it on a named machine to store one concrete type without
/// boxing. Wrap it in [`Pending`](crate::Pending) to get a real [`Future`](std::future::Future), or push it
/// into a [`Tasks`] set.
///
/// This exists because a kio [`Waiter`] holds the strong `Arc<Waker>` while the
/// channel's [`crate::WaiterList`] keeps only a `Weak`. A bare [`Future`](std::future::Future) would have
/// to park the strong `Waiter` in a field for as long as it stays pending (or lose
/// its wakeup); [`Pending`](crate::Pending) does that once so each implementor doesn't have to.
pub trait Task {
	/// The value the computation resolves to.
	type Output;

	/// Poll for the output, registering `waiter` with the relevant channels if not
	/// yet ready.
	fn poll(&mut self, waiter: &Waiter) -> Poll<Self::Output>;
}

impl<F, R> Task for F
where
	F: FnMut(&Waiter) -> Poll<R>,
{
	type Output = R;

	fn poll(&mut self, waiter: &Waiter) -> Poll<R> {
		self(waiter)
	}
}

impl<T: Task<Output = ()>> Tasks<T> {
	/// Poll every task that is new or was woken since the last call, retiring
	/// the ones that return `Ready`.
	///
	/// `Ready` when the set is empty, like `FuturesUnordered` reporting `None`.
	/// A long-lived driver composes at the poll level: call this as one arm of
	/// its own poll function and treat `Ready` as "drained for now" (the parent
	/// waker is registered even then, so a later [`push`](Self::push) wakes the
	/// owner). Do NOT wrap an empty set in [`wait`](crate::wait) inside a select
	/// loop: the future completes immediately and the loop spins, the same
	/// footgun as selecting on an empty `FuturesUnordered`'s `next()`; guard
	/// such an arm with [`is_empty`](Self::is_empty).
	/// `waiter` is registered for the next task wake or push; the tasks
	/// themselves park on their own wakers.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll(&mut self, waiter: &Waiter) -> Poll<()> {
		self.poll_each(waiter, |_, ()| {})
	}

	/// [`poll`](Self::poll) again while a pass woke a task, up to `budget` passes,
	/// returning how many ran.
	///
	/// A wake chain no deeper than the budget completes in this one call: a task
	/// woken by another (or pushed) during a pass runs in the next pass. Each pass
	/// still snapshots before running anything, so a chain deeper than the budget,
	/// or a task that wakes itself every poll, takes `budget` steps and leaves the
	/// rest to the next call, waking the owner as [`poll`](Self::poll) does.
	///
	/// For an owner that runs its set until it is quiet before blocking, such as
	/// an executor's turn. Run the call inside the owner's [`Waiter::batch`], or
	/// the wakes that a later pass takes still wake the owner.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_passes(&mut self, waiter: &Waiter, budget: NonZeroUsize) -> usize {
		self.passes(waiter, budget, &mut |_, ()| {})
	}
}

impl<T: Task> Tasks<T> {
	/// [`poll`](Self::poll) a set whose tasks resolve to a value: `done` takes
	/// each task that returned `Ready`, with its output, as it retires.
	#[cfg_attr(feature = "sim", track_caller)]
	pub fn poll_each(&mut self, waiter: &Waiter, mut done: impl FnMut(T, T::Output)) -> Poll<()> {
		self.passes(waiter, NonZeroUsize::MIN, &mut done);
		match self.len {
			0 => crate::coop::ready(()),
			_ => Poll::Pending,
		}
	}

	/// Run passes until one wakes nothing or `budget` have run; returns how many ran.
	#[cfg_attr(feature = "sim", track_caller)]
	fn passes(&mut self, waiter: &Waiter, budget: NonZeroUsize, done: &mut impl FnMut(T, T::Output)) -> usize {
		{
			let mut parent = self.shared.parent.lock().unwrap();
			let waker = waiter.waker();
			if !parent.as_ref().is_some_and(|w| w.will_wake(waker)) {
				*parent = Some(waker.clone());
			}
		}
		let mut ran = 0;
		loop {
			// Re-arm before sweeping: a wake landing mid-pass must nudge the owner
			// again, since its word will already have been snapshotted. The same
			// flag tells the loop whether the pass woke anything.
			//
			// Acquire/release is enough, though this store is followed by reads of
			// other atomics: the pass takes each level with an RMW and a waker marks it
			// with one, so the two meet on one location. A mark that makes a level
			// nonzero either precedes the pass's `swap(0)` of that level in its
			// modification order, so the pass takes it, or reads from that swap
			// (directly or through other wakers' RMWs), which orders this store before
			// the waker's `pending.swap`. That swap then reads `false` and wakes the
			// parent, or a later waker's `true`, from a waker that did. A wake into a
			// level already nonzero is covered by the waker that made it nonzero, the
			// same argument one level up (see `wake_by_ref`), ending at `ready`, which
			// every pass swaps. A plain load on either side would be the
			// store-buffering (Dekker) shape that loses wakes, so keep both sides RMWs.
			self.shared.pending.store(false, Ordering::Release);
			self.pass(done);
			ran += 1;
			// A `true` this misses belongs to a waker that saw `false` and woke the parent.
			if ran == budget.get() || !self.shared.pending.load(Ordering::Acquire) {
				return ran;
			}
		}
	}

	/// Run every task woken before the pass began.
	#[cfg_attr(feature = "sim", track_caller)]
	fn pass(&mut self, done: &mut impl FnMut(T, T::Output)) {
		// One snapshot per pass, taken in full before any task runs:
		// `swap(0)` takes the woken bits and clears them, so a task woken
		// during the pass (by another task or a self-wake) lands in the next
		// pass wherever its slot sits, never this one. Dispatching straight off
		// the words instead would run a forward wake chain in a single pass,
		// starving the caller's other arms. Each level is cleared before the
		// level below it is read, the order the wakers' marks rely on.
		let mut scratch = std::mem::take(&mut self.scratch);
		scratch.clear();
		let mut ready = self.shared.ready.swap(0, Ordering::AcqRel);
		while ready != 0 {
			let first = ready.trailing_zeros() as usize;
			ready &= ready - 1;
			for (chunk_index, chunk) in self.chunks.iter().enumerate().skip(first).step_by(WORD_BITS) {
				let mut words = chunk.summary.swap(0, Ordering::AcqRel);
				while words != 0 {
					let word = words.trailing_zeros() as usize;
					words &= words - 1;
					let bits = chunk.words[word].swap(0, Ordering::AcqRel);
					if bits != 0 {
						scratch.push((chunk_index * CHUNK_WORDS + word, bits));
					}
				}
			}
		}
		// Up to 64 chunks the bits visit them in order; past that, a bit's chunks
		// interleave with the next bit's.
		if self.chunks.len() > WORD_BITS {
			scratch.sort_unstable_by_key(|&(word, _)| word);
		}

		#[cfg(feature = "sim")]
		if crate::clock::sim::probing() {
			self.probe(done);
			self.scratch = scratch;
			return;
		}

		let slots = self.children.len();
		let mut advanced = false;
		// Visit `next..slots`, then wrap through `0..next`. The snapshot stays
		// word-packed; only the boundary words need masks.
		for (from, to) in [(self.next.min(slots), slots), (0, self.next.min(slots))] {
			if from == to {
				continue;
			}
			let first_word = from / WORD_BITS;
			let last_word = (to - 1) / WORD_BITS;
			let start = scratch.partition_point(|&(word, _)| word < first_word);
			for &(word_index, word) in &scratch[start..] {
				if word_index > last_word {
					break;
				}
				let mut bits = word;
				if word_index == first_word {
					bits &= u64::MAX << (from % WORD_BITS);
				}
				if word_index == last_word && !to.is_multiple_of(WORD_BITS) {
					bits &= (1 << (to % WORD_BITS)) - 1;
				}
				while bits != 0 {
					let bit = bits.trailing_zeros() as usize;
					bits &= bits - 1;
					let index = word_index * WORD_BITS + bit;
					// A stale bit (the occupant finished; maybe the slot was
					// reused) is skipped or costs one spurious poll; both are
					// harmless.
					let Some(occupant) = self.children.get_mut(index).and_then(Option::as_mut) else {
						continue;
					};
					if !advanced {
						self.next = (index + 1) % slots;
						advanced = true;
					}
					let cx = Context::from_waker(&self.wakers[index]);

					// Each child is its own task, so a large sweep of finite children is not
					// one spinning poll.
					#[cfg(feature = "sim")]
					let _scope = crate::coop::child();
					if let Poll::Ready(output) = occupant.park.poll(&cx, |waiter| occupant.task.poll(waiter)) {
						let occupant = self.children[index].take().expect("polled slot is occupied");
						self.free.push(index);
						self.len -= 1;
						done(occupant.task, output);
					}
				}
			}
		}
		self.scratch = scratch;
	}

	/// [`pass`](Self::pass) while the simulator probes for lost wakeups: every child,
	/// once each in slot order, blaming the first that progresses though nothing woke it.
	#[cfg(feature = "sim")]
	fn probe(&mut self, done: &mut impl FnMut(T, T::Output)) {
		for index in 0..self.children.len() {
			let Some(occupant) = self.children[index].as_mut() else {
				continue;
			};
			let events = crate::clock::sim::events();
			let cx = Context::from_waker(&self.wakers[index]);

			let poll = {
				let _scope = crate::coop::child();
				occupant.park.poll(&cx, |waiter| occupant.task.poll(waiter))
			};
			if poll.is_ready() || crate::clock::sim::events() != events {
				crate::clock::sim::blame(self.sim[index].location, index);
			}
			if let Poll::Ready(output) = poll {
				let occupant = self.children[index].take().expect("polled slot is occupied");
				self.free.push(index);
				self.len -= 1;
				done(occupant.task, output);
			}
		}
	}
}

impl<T> Default for Tasks<T> {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests;

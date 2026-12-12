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
					let child_waiter = occupant.park.hold(&cx);
					// Each child is its own task, so a large sweep of finite children is not
					// one spinning poll.
					#[cfg(feature = "sim")]
					let _scope = crate::coop::child();
					if let Poll::Ready(output) = occupant.task.poll(child_waiter) {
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
			let child_waiter = occupant.park.hold(&cx);
			let poll = {
				let _scope = crate::coop::child();
				occupant.task.poll(child_waiter)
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
mod tests {
	use super::*;
	use std::sync::{Mutex, atomic::AtomicUsize};

	/// A task counting its polls, finishing when its gate opens. A factory
	/// returning `impl FnMut` mints one closure type, so every task from it
	/// shares a set without boxing.
	fn gated(gate: crate::Consumer<bool>, polls: Arc<AtomicUsize>) -> impl FnMut(&Waiter) -> Poll<()> {
		move |waiter| {
			polls.fetch_add(1, Ordering::SeqCst);
			match gate.poll(waiter, |open| match **open {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(_) => Poll::Ready(()),
				Poll::Pending => Poll::Pending,
			}
		}
	}

	fn open(gate: &crate::Producer<bool>) {
		let Ok(mut state) = gate.write() else {
			panic!("gate closed")
		};
		*state = true;
	}

	/// A wake aimed at one task polls only that task.
	#[test]
	fn a_wake_polls_only_its_task() {
		let mut tasks = Tasks::new();
		let (a_gate, a_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
		tasks.push(gated(a_gate.consume(), a_polls.clone()));
		let (_b_gate, b_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
		tasks.push(gated(_b_gate.consume(), b_polls.clone()));

		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!((a_polls.load(Ordering::SeqCst), b_polls.load(Ordering::SeqCst)), (1, 1));

		// Waking a's gate must re-poll a alone.
		open(&a_gate);
		assert!(tasks.poll(&waiter).is_pending(), "b is still live");
		assert_eq!(a_polls.load(Ordering::SeqCst), 2, "a was woken");
		assert_eq!(b_polls.load(Ordering::SeqCst), 1, "b was not");
	}

	/// Finished tasks retire, their slots are reused, and an empty set is Ready.
	#[test]
	fn finished_tasks_retire_and_slots_recycle() {
		let mut tasks = Tasks::new();
		let a_gate = crate::Producer::new(false);
		tasks.push(gated(a_gate.consume(), Arc::new(AtomicUsize::new(0))));
		let b_gate = crate::Producer::new(false);
		tasks.push(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert_eq!(tasks.len(), 2);

		let waiter = Waiter::noop();
		open(&a_gate);
		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(tasks.len(), 1);

		// The freed slot is reused without growing the slab.
		let c_gate = crate::Producer::new(false);
		tasks.push(gated(c_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert_eq!(tasks.children.len(), 2);

		open(&b_gate);
		open(&c_gate);
		assert!(tasks.poll(&waiter).is_ready(), "an empty set is Ready");
		assert!(tasks.is_empty());
	}

	/// A removed task is gone at once, and its key never names the task that
	/// reuses its slot.
	#[test]
	fn removed_tasks_free_their_slot_and_key() {
		let mut tasks = Tasks::new();
		let (a_gate, a_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
		let a = tasks.insert(gated(a_gate.consume(), a_polls.clone()));
		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_pending());

		assert!(tasks.remove(a).is_some());
		assert!(tasks.is_empty());
		// Its pending wake is dropped with it.
		open(&a_gate);
		assert!(tasks.poll(&waiter).is_ready());
		assert_eq!(a_polls.load(Ordering::SeqCst), 1);

		let b_gate = crate::Producer::new(false);
		let b = tasks.insert(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert_eq!(tasks.children.len(), 1, "b reuses a's slot");
		assert!(tasks.remove(a).is_none(), "a stale key names nothing");
		assert!(tasks.remove(b).is_some());
		assert!(tasks.remove(b).is_none());
	}

	/// `poll_each` hands back each task that resolves, with its output.
	#[test]
	fn poll_each_hands_back_outputs() {
		/// Resolves to ten times its id once the gate opens.
		struct Tagged {
			id: usize,
			gate: crate::Consumer<bool>,
		}
		impl Task for Tagged {
			type Output = usize;

			fn poll(&mut self, waiter: &Waiter) -> Poll<usize> {
				match self.gate.poll(waiter, |open| match **open {
					true => Poll::Ready(()),
					false => Poll::Pending,
				}) {
					Poll::Ready(_) => Poll::Ready(self.id * 10),
					Poll::Pending => Poll::Pending,
				}
			}
		}

		let mut tasks = Tasks::new();
		let gate = crate::Producer::new(false);
		for id in 0..3 {
			tasks.push(Tagged {
				id,
				gate: gate.consume(),
			});
		}

		let waiter = Waiter::noop();
		let mut done = Vec::new();
		assert!(
			tasks
				.poll_each(&waiter, |task, out| done.push((task.id, out)))
				.is_pending()
		);
		assert!(done.is_empty());

		open(&gate);
		assert!(
			tasks
				.poll_each(&waiter, |task, out| done.push((task.id, out)))
				.is_ready()
		);
		done.sort();
		assert_eq!(done, [(0, 0), (1, 10), (2, 20)]);
	}

	/// A boxed set mixes shapes: a plain closure and an adapted future.
	#[test]
	fn boxed_tasks_mix_closures_and_futures() {
		type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

		let ran = Arc::new(AtomicUsize::new(0));
		let mut tasks: Tasks<Boxed> = Tasks::new();

		let counted = ran.clone();
		tasks.push(Box::new(move |_waiter| {
			counted.fetch_add(1, Ordering::SeqCst);
			Poll::Ready(())
		}));

		let counted = ran.clone();
		let mut fut = Box::pin(async move {
			counted.fetch_add(1, Ordering::SeqCst);
		});
		tasks.push(Box::new(move |waiter: &Waiter| waiter.poll_future(fut.as_mut())));

		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_ready());
		assert_eq!(ran.load(Ordering::SeqCst), 2);
	}

	/// The owner is woken by a task wake and by a push, so neither is lost when
	/// it happens between polls. A burst of edges before the next poll coalesces
	/// into one nudge; the outstanding nudge covers them all.
	#[test]
	fn task_wakes_and_pushes_reach_the_owner() {
		struct Flag(AtomicBool);
		impl Wake for Flag {
			fn wake(self: Arc<Self>) {
				self.0.store(true, Ordering::SeqCst);
			}
		}

		let mut tasks = Tasks::new();
		let gate = crate::Producer::new(false);
		tasks.push(gated(gate.consume(), Arc::new(AtomicUsize::new(0))));

		let flag = Arc::new(Flag(AtomicBool::new(false)));
		let waiter = Waiter::new(Waker::from(flag.clone()));
		assert!(tasks.poll(&waiter).is_pending());

		open(&gate);
		assert!(flag.0.swap(false, Ordering::SeqCst), "the task wake missed the owner");

		// A second edge before the poll is covered by the outstanding nudge.
		let b_gate = crate::Producer::new(false);
		tasks.push(gated(b_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert!(!flag.0.load(Ordering::SeqCst), "coalesced into the outstanding nudge");

		// Once the owner polls, the next edge nudges again.
		assert!(tasks.poll(&waiter).is_pending());
		let c_gate = crate::Producer::new(false);
		tasks.push(gated(c_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert!(flag.0.load(Ordering::SeqCst), "the push missed the owner");
	}

	/// A wake landing mid-pass runs in the NEXT owner poll, wherever the woken
	/// slot sits: the snapshot is taken in full before any task runs, so a task
	/// in an early slot waking one in a later slot (here, across a word
	/// boundary) cannot chain execution into a single pass.
	#[test]
	fn a_mid_pass_wake_lands_in_the_next_pass() {
		type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

		let mut tasks: Tasks<Boxed> = Tasks::new();

		// Slot 0: when its gate opens, it opens B's gate and finishes.
		let a_gate = crate::Producer::new(false);
		let b_gate = crate::Producer::new(false);
		let a_consumer = a_gate.consume();
		let b_opener = b_gate.clone();
		tasks.push(Box::new(move |waiter: &Waiter| {
			match a_consumer.poll(waiter, |open| match **open {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
				Poll::Ready(_) => {
					if let Ok(mut open) = b_opener.write() {
						*open = true;
					}
					Poll::Ready(())
				}
				Poll::Pending => Poll::Pending,
			}
		}));

		// Fillers so B lands in the next bitset word (slot 64).
		let fillers: Vec<_> = (1..WORD_BITS)
			.map(|_| {
				let gate = crate::Producer::new(false);
				let mut task = gated(gate.consume(), Arc::new(AtomicUsize::new(0)));
				tasks.push(Box::new(move |waiter: &Waiter| task(waiter)));
				gate
			})
			.collect();

		let b_polls = Arc::new(AtomicUsize::new(0));
		let mut b = gated(b_gate.consume(), b_polls.clone());
		tasks.push(Box::new(move |waiter: &Waiter| b(waiter)));

		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(b_polls.load(Ordering::SeqCst), 1, "the initial poll parks B");

		// Fire A: its pass opens B's gate, but B runs next pass, not this one.
		open(&a_gate);
		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(b_polls.load(Ordering::SeqCst), 1, "B's wake lands in the next pass");

		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(b_polls.load(Ordering::SeqCst), 2, "the next pass runs B");
		drop(fillers);
	}

	/// A pass budget runs a forward wake chain up to the budget in one call and
	/// no further: each pass still snapshots before running anything, so the
	/// step past the budget lands in the next call and wakes the owner.
	#[test]
	fn a_pass_budget_bounds_a_wake_chain() {
		type Gates = Vec<crate::Producer<bool>>;
		type Set = Tasks<Box<dyn FnMut(&Waiter) -> Poll<()>>>;

		/// A chain of parked tasks a word apart, each opening the next gate when its
		/// own opens, with the first gate open.
		fn chain(tasks: &mut Set, links: usize) -> (Gates, Vec<Arc<AtomicUsize>>) {
			let gates: Gates = (0..=links).map(|_| crate::Producer::new(false)).collect();
			let mut polls = Vec::new();
			for link in 0..links {
				let consumer = gates[link].consume();
				let next = gates[link + 1].clone();
				let count = Arc::new(AtomicUsize::new(0));
				polls.push(count.clone());
				tasks.push(Box::new(move |waiter: &Waiter| {
					count.fetch_add(1, Ordering::SeqCst);
					match consumer.poll(waiter, |open| match **open {
						true => Poll::Ready(()),
						false => Poll::Pending,
					}) {
						Poll::Ready(_) => {
							open(&next);
							Poll::Ready(())
						}
						Poll::Pending => Poll::Pending,
					}
				}));
				// Fillers so each link sits in a later word than the one before.
				for _ in 1..WORD_BITS {
					tasks.push(Box::new(|_: &Waiter| Poll::Pending));
				}
			}
			assert!(tasks.poll(&Waiter::noop()).is_pending(), "every link parks");
			open(&gates[0]);
			(gates, polls)
		}

		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waiter = Waiter::new(Waker::from(wakes.clone()));
		let budget = NonZeroUsize::new(3).unwrap();

		// Within the budget: the whole chain runs in one call, which then finds
		// nothing left to run.
		let mut tasks = Tasks::new();
		let (_gates, polls) = chain(&mut tasks, 2);
		assert_eq!(tasks.poll_passes(&waiter, budget), 2, "two links, then quiet");
		let counts: Vec<_> = polls.iter().map(|count| count.load(Ordering::SeqCst)).collect();
		assert_eq!(counts, [2, 2], "the woken link ran in the same call");

		// Past it: the fourth link waits for the next call, and the owner is told.
		let mut tasks = Tasks::new();
		let (_gates, polls) = chain(&mut tasks, 4);
		wakes.0.store(0, Ordering::SeqCst);
		assert_eq!(tasks.poll_passes(&waiter, budget), 3, "the budget");
		let counts: Vec<_> = polls.iter().map(|count| count.load(Ordering::SeqCst)).collect();
		assert_eq!(counts, [2, 2, 2, 1], "three steps of the chain, no more");
		assert!(wakes.0.load(Ordering::SeqCst) > 0, "the step left over woke the owner");
		assert_eq!(tasks.poll_passes(&waiter, budget), 1, "the last step, then quiet");
		assert_eq!(polls[3].load(Ordering::SeqCst), 2);
	}

	/// A task waking itself on every poll runs once per pass, so a budget bounds
	/// it rather than letting it spin the call.
	#[test]
	fn a_self_waking_task_spends_the_budget_and_stops() {
		let mut tasks = Tasks::new();
		let polls = Arc::new(AtomicUsize::new(0));
		let counted = polls.clone();
		tasks.push(move |waiter: &Waiter| {
			counted.fetch_add(1, Ordering::SeqCst);
			waiter.waker().wake_by_ref();
			Poll::Pending
		});

		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waiter = Waiter::new(Waker::from(wakes.clone()));
		let references = Arc::strong_count(&tasks.shared);
		let ran = waiter.batch(|| tasks.poll_passes(&waiter, NonZeroUsize::new(4).unwrap()));
		assert_eq!(ran, 4);
		assert_eq!(polls.load(Ordering::SeqCst), 4, "once per pass");
		assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "one wake for the work left over");
		assert_eq!(Arc::strong_count(&tasks.shared), references, "a batch retained a wake");
	}

	/// A retired occupant's leftover waker firing into a reused slot costs at
	/// most one spurious poll of the new occupant, never a double poll: the
	/// slot's single bit coalesces the stale wake with any real one.
	#[test]
	fn a_stale_wake_costs_at_most_one_spurious_poll() {
		let mut tasks = Tasks::new();

		// The first occupant parks, capturing its slot waker, then finishes.
		let a_gate = crate::Producer::new(false);
		tasks.push(gated(a_gate.consume(), Arc::new(AtomicUsize::new(0))));
		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_pending());
		let stale = tasks.wakers[0].clone();
		open(&a_gate);
		assert!(tasks.poll(&waiter).is_ready(), "the first occupant retired");

		// The slot is reused; the stale waker fires alongside the push.
		let b_gate = crate::Producer::new(false);
		let b_polls = Arc::new(AtomicUsize::new(0));
		tasks.push(gated(b_gate.consume(), b_polls.clone()));
		stale.wake();

		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(b_polls.load(Ordering::SeqCst), 1, "one poll, not two");
	}

	/// A removed task's leftover waker firing into its reused slot costs the new
	/// occupant at most one spurious poll; the occupant keeps its own key and
	/// still finishes on its own wake.
	#[test]
	fn a_removed_tasks_wake_into_a_reused_slot_is_harmless() {
		let mut tasks = Tasks::new();
		let waiter = Waiter::noop();

		// Two occupants park, so each slot's waker was handed out, then are removed.
		let (_a_gate, _c_gate) = (crate::Producer::new(false), crate::Producer::new(false));
		let a = tasks.insert(gated(_a_gate.consume(), Arc::new(AtomicUsize::new(0))));
		let c = tasks.insert(gated(_c_gate.consume(), Arc::new(AtomicUsize::new(0))));
		assert!(tasks.poll(&waiter).is_pending());
		let stale = tasks.wakers.clone();
		assert!(tasks.remove(a).is_some());
		assert!(tasks.remove(c).is_some());

		// Both slots are reused, and the new occupants take their first polls.
		let (b_gate, b_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
		let b = tasks.insert(gated(b_gate.consume(), b_polls.clone()));
		let (_d_gate, d_polls) = (crate::Producer::new(false), Arc::new(AtomicUsize::new(0)));
		let d = tasks.insert(gated(_d_gate.consume(), d_polls.clone()));
		assert_eq!(tasks.children.len(), 2, "b and d reuse the removed slots");
		assert!(tasks.poll(&waiter).is_pending());

		// The removed tasks' wakers fire: one spurious poll each, then nothing.
		for waker in &stale {
			waker.wake_by_ref();
		}
		assert!(tasks.poll(&waiter).is_pending());
		assert!(tasks.poll(&waiter).is_pending());
		let polls = |polls: &AtomicUsize| polls.load(Ordering::SeqCst);
		assert_eq!((polls(&b_polls), polls(&d_polls)), (2, 2), "one spurious poll each");

		// Keys still name the live occupants, never the removed ones.
		assert!(tasks.remove(a).is_none());
		assert!(tasks.remove(c).is_none());
		assert!(tasks.remove(d).is_some());

		// b finishes on its own wake and is handed back.
		open(&b_gate);
		let mut finished = 0;
		assert!(tasks.poll_each(&waiter, |_, ()| finished += 1).is_ready());
		assert_eq!((finished, polls(&b_polls)), (1, 3));
		assert!(tasks.remove(b).is_none(), "a finished task's key names nothing");
	}

	/// Counts the owner's wakes.
	struct Wakes(AtomicUsize);

	impl Wake for Wakes {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}

	/// A task woken by a thread-local's destructor, after the batch scope's own
	/// thread-local is gone, still wakes the owner rather than panicking there.
	#[test]
	fn a_wake_during_thread_teardown_reaches_the_owner() {
		type Set = Tasks<Box<dyn FnMut(&Waiter) -> Poll<()>>>;
		struct Teardown {
			gate: crate::Producer<bool>,
			_tasks: Set,
		}
		impl Drop for Teardown {
			fn drop(&mut self) {
				open(&self.gate);
			}
		}
		std::thread_local! {
			static TEARDOWN: RefCell<Option<Teardown>> = const { RefCell::new(None) };
		}

		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waker = Waker::from(wakes.clone());
		std::thread::spawn(move || {
			// Touched before the batch scope, so destroyed after it: destructors run LIFO.
			TEARDOWN.with(|_| {});
			let gate = crate::Producer::new(false);
			let mut tasks: Set = Tasks::new();
			tasks.push(Box::new(gated(gate.consume(), Arc::new(AtomicUsize::new(0)))));
			let waiter = Waiter::new(waker);
			assert!(waiter.batch(|| tasks.poll(&waiter)).is_pending());
			TEARDOWN.with(|teardown| *teardown.borrow_mut() = Some(Teardown { gate, _tasks: tasks }));
		})
		.join()
		.unwrap();
		assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the teardown wake was lost");
	}

	/// A task running a batch of its own inside its owner's batch still has its
	/// wakes of the owner's set held for the owner: a later pass that takes them
	/// leaves the owner unwoken, and one the budget leaves over wakes it on return.
	#[test]
	fn a_nested_batch_holds_wakes_for_the_outer_batch() {
		type Boxed = Box<dyn FnMut(&Waiter) -> Poll<()>>;

		for (budget, b_ran, owner_wakes) in [(2, 1, 0), (1, 0, 1)] {
			let mut tasks: Tasks<Boxed> = Tasks::new();
			let a_gate = crate::Producer::new(false);
			let a_consumer = a_gate.consume();
			let b_gate = crate::Producer::new(false);
			let b_opener = b_gate.clone();
			// When its gate opens, A opens B's from inside a batch of its own, the
			// way a session driver polls its children.
			tasks.push(Box::new(move |waiter: &Waiter| {
				waiter.batch(|| {
					match a_consumer.poll(waiter, |open| match **open {
						true => Poll::Ready(()),
						false => Poll::Pending,
					}) {
						Poll::Ready(_) => {
							open(&b_opener);
							Poll::Ready(())
						}
						Poll::Pending => Poll::Pending,
					}
				})
			}));
			let b_polls = Arc::new(AtomicUsize::new(0));
			tasks.push(Box::new(gated(b_gate.consume(), b_polls.clone())));

			let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
			let waiter = Waiter::new(Waker::from(wakes.clone()));
			assert!(tasks.poll(&waiter).is_pending(), "both park");
			open(&a_gate);
			wakes.0.store(0, Ordering::SeqCst);

			let budget = NonZeroUsize::new(budget).unwrap();
			let references = Arc::strong_count(&tasks.shared);
			let ran = waiter.batch(|| tasks.poll_passes(&waiter, budget));
			assert_eq!(Arc::strong_count(&tasks.shared), references, "a batch retained a wake");
			assert_eq!(ran, budget.get());
			assert_eq!(b_polls.load(Ordering::SeqCst), 1 + b_ran, "budget {budget}");
			assert_eq!(wakes.0.load(Ordering::SeqCst), owner_wakes, "budget {budget}");
		}
	}

	/// An owner whose poll wakes a task in its own set, then polls the set, took that
	/// wake in the same pass: the executor must not be asked to poll it again.
	#[test]
	fn a_wake_from_the_owners_own_poll_is_not_redelivered() {
		let mut tasks = Tasks::new();
		let gate = crate::Producer::new(false);
		let polls = Arc::new(AtomicUsize::new(0));
		tasks.push(gated(gate.consume(), polls.clone()));
		let _parked = crate::Producer::new(false);
		tasks.push(gated(_parked.consume(), Arc::new(AtomicUsize::new(0))));

		let opening = std::cell::Cell::new(false);
		let mut owner = std::pin::pin!(crate::wait(|waiter: &Waiter| {
			waiter.batch(|| {
				if opening.take() {
					open(&gate);
				}
				tasks.poll(waiter)
			})
		}));
		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waker = Waker::from(wakes.clone());
		let mut cx = Context::from_waker(&waker);

		assert!(owner.as_mut().poll(&mut cx).is_pending());
		opening.set(true);
		assert!(owner.as_mut().poll(&mut cx).is_pending());
		assert_eq!(polls.load(Ordering::SeqCst), 2, "the woken task ran in that pass");
		assert_eq!(
			wakes.0.load(Ordering::SeqCst),
			0,
			"the owner was woken for a wake it took"
		);
	}

	/// The same wake, when the owner's poll returns without polling the set again,
	/// still reaches the owner as it returns.
	#[test]
	fn a_held_wake_lands_when_the_set_is_not_polled() {
		let mut tasks = Tasks::new();
		let gate = crate::Producer::new(false);
		let polls = Arc::new(AtomicUsize::new(0));
		tasks.push(gated(gate.consume(), polls.clone()));

		let mut first = true;
		let mut owner = std::pin::pin!(crate::wait(|waiter: &Waiter| {
			waiter.batch(|| {
				if std::mem::take(&mut first) {
					let _ = tasks.poll(waiter);
					open(&gate);
					return Poll::Pending;
				}
				tasks.poll(waiter)
			})
		}));
		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waker = Waker::from(wakes.clone());
		let mut cx = Context::from_waker(&waker);

		assert!(owner.as_mut().poll(&mut cx).is_pending());
		assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the held wake was lost");
		assert!(owner.as_mut().poll(&mut cx).is_ready());
		assert_eq!(polls.load(Ordering::SeqCst), 2);
	}

	/// A task is allowed to self-wake before returning Pending. Such a task must
	/// be polled once per owner poll, not spun on inside it, or it starves the
	/// caller's other arms; the re-queue instead wakes the owner for the next
	/// round.
	#[test]
	fn a_self_waking_task_yields_to_the_owner() {
		struct Flag(AtomicBool);
		impl Wake for Flag {
			fn wake(self: Arc<Self>) {
				self.0.store(true, Ordering::SeqCst);
			}
		}

		let mut tasks = Tasks::new();
		let polls = Arc::new(AtomicUsize::new(0));
		let counted = polls.clone();
		tasks.push(move |waiter: &Waiter| {
			counted.fetch_add(1, Ordering::SeqCst);
			waiter.waker().wake_by_ref();
			Poll::Pending
		});

		let flag = Arc::new(Flag(AtomicBool::new(false)));
		let waiter = Waiter::new(Waker::from(flag.clone()));

		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(polls.load(Ordering::SeqCst), 1, "one poll per owner poll");
		assert!(flag.0.swap(false, Ordering::SeqCst), "the re-queue must wake the owner");

		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(
			polls.load(Ordering::SeqCst),
			2,
			"the next owner poll runs the task again"
		);
	}

	/// Wake-all resources must not always hand the first chance to the lowest
	/// task slot. Rotating the leading task lets every contender make progress.
	#[test]
	fn self_waking_tasks_rotate_the_leading_slot() {
		fn task(id: usize, order: Arc<Mutex<Vec<usize>>>) -> impl FnMut(&Waiter) -> Poll<()> {
			move |waiter| {
				order.lock().unwrap().push(id);
				waiter.waker().wake_by_ref();
				Poll::Pending
			}
		}

		let order = Arc::new(Mutex::new(Vec::new()));
		let mut tasks = Tasks::new();
		for id in 0..3 {
			tasks.push(task(id, order.clone()));
		}

		let waiter = Waiter::noop();
		for _ in 0..3 {
			assert!(tasks.poll(&waiter).is_pending());
		}
		assert_eq!(*order.lock().unwrap(), [0, 1, 2, 1, 2, 0, 2, 0, 1]);
	}

	/// Past 64 chunks a bit of the top index word stands for every 64th chunk:
	/// each woken task still runs exactly once, in rotated slot order, and a
	/// chunk sharing a woken chunk's bit is not polled for it.
	#[test]
	#[cfg_attr(miri, ignore = "65 chunks of tasks take too long to interpret")]
	fn wakes_past_64_chunks_run_in_slot_order() {
		fn task(id: usize, order: Arc<Mutex<Vec<usize>>>) -> impl FnMut(&Waiter) -> Poll<()> {
			move |_| {
				order.lock().unwrap().push(id);
				Poll::Pending
			}
		}

		let order = Arc::new(Mutex::new(Vec::new()));
		let mut tasks = Tasks::new();
		let slots = 66 * CHUNK_SLOTS;
		for id in 0..slots {
			tasks.push(task(id, order.clone()));
		}
		let waiter = Waiter::noop();
		assert!(tasks.poll(&waiter).is_pending());
		assert_eq!(order.lock().unwrap().len(), slots, "every new task ran once");
		order.lock().unwrap().clear();

		// Chunks 1 and 65 share a top bit, as do 0 and 64; chunk 2 has its own.
		let woken = [
			65 * CHUNK_SLOTS + 3,
			CHUNK_SLOTS + 7,
			2 * CHUNK_SLOTS,
			64 * CHUNK_SLOTS,
			5,
		];
		for &slot in &woken {
			tasks.wakers[slot].wake_by_ref();
		}
		assert!(tasks.poll(&waiter).is_pending());
		let mut sorted = woken;
		sorted.sort();
		assert_eq!(
			*order.lock().unwrap(),
			sorted,
			"ascending slot order from the rotation point"
		);
		order.lock().unwrap().clear();

		// The rotation point moved past the first slot run, which now runs last.
		for &slot in &woken {
			tasks.wakers[slot].wake_by_ref();
		}
		assert!(tasks.poll(&waiter).is_pending());
		let mut rotated = sorted[1..].to_vec();
		rotated.push(sorted[0]);
		assert_eq!(*order.lock().unwrap(), rotated);

		order.lock().unwrap().clear();
		assert!(tasks.poll(&waiter).is_pending());
		assert!(order.lock().unwrap().is_empty(), "nothing was woken");
	}

	/// Wakes from other threads racing the owner's polls are never lost: every
	/// task woken after its last poll runs again.
	#[test]
	fn concurrent_wakes_are_never_lost() {
		const TASKS: usize = 3 * CHUNK_SLOTS;
		const THREADS: usize = 4;
		const ROUNDS: usize = if cfg!(miri) { 16 } else { 2_000 };

		// Each task records the highest wake count it has observed.
		let counts: Arc<Vec<AtomicUsize>> = Arc::new((0..TASKS).map(|_| AtomicUsize::new(0)).collect());
		let seen: Arc<Vec<AtomicUsize>> = Arc::new((0..TASKS).map(|_| AtomicUsize::new(0)).collect());
		let mut tasks = Tasks::new();
		for id in 0..TASKS {
			let (counts, seen) = (counts.clone(), seen.clone());
			tasks.push(move |_: &Waiter| {
				seen[id].store(counts[id].load(Ordering::SeqCst), Ordering::SeqCst);
				Poll::Pending
			});
		}

		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let waiter = Waiter::new(Waker::from(wakes.clone()));
		assert!(tasks.poll(&waiter).is_pending());
		let wakers: Arc<Vec<Waker>> = Arc::new(tasks.wakers.clone());

		let threads: Vec<_> = (0..THREADS)
			.map(|thread| {
				let (counts, wakers) = (counts.clone(), wakers.clone());
				std::thread::spawn(move || {
					// Spread each thread's wakes over every word and chunk.
					let mut slot = thread * 997;
					for _ in 0..ROUNDS {
						for _ in 0..8 {
							slot = (slot + 4099) % TASKS;
							counts[slot].fetch_add(1, Ordering::SeqCst);
							wakers[slot].wake_by_ref();
						}
					}
				})
			})
			.collect();
		// Poll while the wakers run: a wake that marks a word or chunk the
		// running poll already passed must stay indexed for a later one.
		while !threads.iter().all(|thread| thread.is_finished()) {
			assert!(tasks.poll(&waiter).is_pending());
		}
		for thread in threads {
			thread.join().unwrap();
		}
		assert!(wakes.0.load(Ordering::SeqCst) > 0, "no wake reached the owner");

		// Every wake is in; one more poll must run each task woken since its last.
		assert!(tasks.poll(&waiter).is_pending());
		for id in 0..TASKS {
			assert_eq!(
				seen[id].load(Ordering::SeqCst),
				counts[id].load(Ordering::SeqCst),
				"task {id} lost a wake"
			);
		}
	}

	/// Drive a set to completion as a future. Generic on purpose: the two tests
	/// below hand this same code to `tokio::spawn` (which demands `Send`) and to
	/// `spawn_local` with `!Send` tasks. Send-ness is inferred from the task
	/// type, never demanded by kio; if either test stops compiling, we failed.
	async fn drive<T: FnMut(&Waiter) -> Poll<()> + Unpin>(mut tasks: Tasks<T>) {
		crate::wait(move |waiter| tasks.poll(waiter)).await
	}

	/// `Send` tasks make a `Send` set: `tokio::spawn` accepts it.
	#[tokio::test]
	async fn send_tasks_drive_on_spawn() {
		let done = Arc::new(AtomicUsize::new(0));

		let mut tasks = Tasks::new();
		let counted = done.clone();
		tasks.push(move |_: &Waiter| {
			counted.fetch_add(1, Ordering::SeqCst);
			Poll::Ready(())
		});

		tokio::spawn(drive(tasks)).await.unwrap();
		assert_eq!(done.load(Ordering::SeqCst), 1);
	}

	/// `!Send` tasks (an `Rc` capture) make a `!Send` set: `spawn_local` drives
	/// the exact same code.
	#[tokio::test]
	async fn local_tasks_drive_on_spawn_local() {
		use std::{cell::Cell, rc::Rc};

		let local = tokio::task::LocalSet::new();
		local
			.run_until(async {
				let done = Rc::new(Cell::new(0));

				let mut tasks = Tasks::new();
				let counted = done.clone();
				tasks.push(move |_: &Waiter| {
					counted.set(counted.get() + 1);
					Poll::Ready(())
				});

				tokio::task::spawn_local(drive(tasks)).await.unwrap();
				assert_eq!(done.get(), 1);
			})
			.await;
	}
}

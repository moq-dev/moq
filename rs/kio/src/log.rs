//! An append-only log whose readers take committed entries by index without a lock.
//!
//! A [`Writer`] appends entries and evicts them from the front. Any number of
//! [`Reader`]s read them: one whose index is below the committed end reads the slot
//! directly, so readers never contend with each other or hold up the writer.
//!
//! The log does not park. Pair it with a channel ([`crate::Producer`]) whose state says
//! whether more entries may come, and append while holding that channel's write guard.
//! A reader that finds no entry re-checks under the channel's lock before parking on
//! it, so it either sees the entry or is woken by the guard that appended it.
//!
//! Entries live in segments whose slots never move, doubling from one slot to 64, so a
//! one-entry log holds one slot. Eviction advances the base, retires each segment
//! wholly below it, and hands the evicted entries of a segment it leaves live to the
//! collector, which drops them in place. A reader holds nothing between reads: it reads
//! through a [`Read`], which pins the log only while it lives. A retired segment is
//! freed, and an evicted entry of a live one dropped, once every pin taken before its
//! eviction is gone (epoch-based reclamation). So whatever readers do, eviction frees an
//! entry's own allocations once it drops and its slot once its segment retires, and a
//! reader that stopped reading finds its entries [`Evicted`] when it comes back.
//!
//! # Verification
//!
//! The append, evict, and read paths carry a Verus proof, and `just verify` checks it: a
//! reader only returns a slot the writer fully wrote and published, in the segment and
//! at the offset its index names, and a slot's address never changes once written. It
//! also proves the converse: every index from the base to the committed end lies in a
//! live segment that published it, so [`Read::get`] reports [`Evicted`] only for an index
//! below the base, and `None` only for one at or past the end, at some step of the log
//! during the call. Readers relate one access to the next through a ghost history of
//! the base, the end, and the oldest live segment, each of which only grows.
//!
//! The proof is written in Verus's attribute syntax, so this file is plain Rust to
//! every other build: contracts sit in `#[cfg_attr(verus_keep_ghost, verus_spec(..))]`,
//! proof steps in `proof!`, `proof_decl!`, and `proof_with!`, and the ghost types and
//! lemmas in `verus!` blocks under `#[cfg(verus_keep_ghost)]`. Only Verus sets that cfg,
//! and only the `verify/` package, which builds these sources for `just verify`, depends
//! on `vstd`, so other builds compile no Verus crate; `log/erased.rs` stands in for its
//! macros.
//!
//! The proof trusts what it does not check, each marked `TRUSTED` below. The main
//! assumptions:
//!
//! - the atomics' orderings (`log/atomic.rs`): Verus reasons as if every access were
//!   sequentially consistent;
//! - a segment's allocation and layout (`Segment::allocate`, `Segment::slot`);
//! - epoch reclamation (`pinned`): a segment a pinned read reached stays allocated
//!   until the pin drops. Retiring and freeing segments and the hint check in
//!   [`Reader::read`] sit outside the proof, so nothing proves an evicted segment
//!   unreachable to a pinned reader.
//!
//! The rest are narrower: the specs of the `SmallVec`, `UnsafeCell`, and epoch types
//! the proof names, and `drain_front`'s split of the segment list (`log/specs.rs`); the
//! heap-byte count's bound in [`Writer::reserve`]; and the unverified helpers marked
//! `external_body`.

use std::{
	alloc::{self, Layout},
	cell::UnsafeCell,
	fmt,
	mem::{MaybeUninit, offset_of},
	panic::{RefUnwindSafe, UnwindSafe},
	ptr::{self, NonNull},
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering, fence},
	},
};

use crossbeam_epoch as epoch;
use smallvec::SmallVec;
#[cfg(verus_keep_ghost)]
use vstd::{
	invariant::{AtomicInvariant, InvariantPredicate},
	open_atomic_invariant,
	prelude::*,
	raw_ptr::PointsTo,
	resource::{
		Loc,
		ghost_var::{GhostVar, GhostVarAuth},
		map::{GhostMapAuth, GhostPersistentPointsTo},
	},
};

#[cfg(not(verus_keep_ghost))]
#[macro_use]
mod erased;

mod atomic;
mod specs;

mod eviction;
pub use eviction::Eviction;

use specs::drain_front;
#[cfg(verus_keep_ghost)]
use specs::items;

#[cfg(verus_keep_ghost)]
use vstd::view::View as _;

// A written slot or a segment's header, frozen: readers share it, nobody writes it again.
#[cfg(verus_only)]
use vstd::shared::Shared as Frozen;
// Verus builds that don't verify erase ghost state; this only names the erased type.
#[cfg(all(verus_keep_ghost, not(verus_only)))]
type Frozen<T> = std::marker::PhantomData<T>;

/// The entry was evicted before the reader got to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Evicted;

impl fmt::Display for Evicted {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "log entry evicted")
	}
}

impl std::error::Error for Evicted {}

/// One entry's storage, written once.
type Slot<T> = UnsafeCell<MaybeUninit<T>>;

/// Slots in the first segment: one, since many logs never hold more.
#[cfg_attr(verus_keep_ghost, verus_verify)]
const FIRST_SEGMENT: usize = 1;

/// Slots in the largest segment, so a long log allocates in steps of this many entries.
#[cfg_attr(verus_keep_ghost, verus_verify)]
const MAX_SEGMENT: usize = 64;

/// A run of `capacity` slots from `start`, written once each, in order. The slots follow
/// the header in the same allocation, so a segment is only ever handled by its pointer.
#[repr(C)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct Segment<T> {
	start: u64,
	capacity: usize,
	/// Slots written so far, from the first. Only the writer stores it, after the slot.
	filled: atomic::Usize,
	/// Leading slots whose entries eviction already handed to the collector to drop, while
	/// the segment still held later ones. Only the writer stores it.
	taken: AtomicUsize,
	/// Owners of the allocation: the writer until it retires the segment, and each
	/// pending drop of entries evicted from it. The last one frees it.
	owners: AtomicUsize,
	/// The segment after this one, set before anything is written into it.
	next: atomic::Ptr<Segment<T>>,
	slots: [Slot<T>; 0],
}

#[cfg(verus_keep_ghost)]
verus! {

/// Where slot `at` of the segment at `segment` holds its entry.
uninterp spec fn slot_ptr<T>(segment: *mut Segment<T>, at: int) -> *mut T;

/// Permissions for a segment's slots, by position.
type Slots<T> = Map<nat, PointsTo<T>>;

/// A segment's lasting entry in the ledger's registry: its pointer and header.
type Mark<T> = GhostPersistentPointsTo<nat, (*mut Segment<T>, Segment<T>)>;

/// A segment just allocated: its header and every slot, none written.
tracked struct Fresh<T> {
	header: PointsTo<Segment<T>>,
	filled: atomic::UsizePerm,
	next: atomic::PtrPerm<Segment<T>>,
	slots: Slots<T>,
}

impl<T> Segment<T> {
	spec fn wf(&self) -> bool {
		&&& 1 <= self.capacity <= MAX_SEGMENT
		&&& self.start + self.capacity <= u64::MAX
	}
}

} // verus!

/// TRUSTED: a segment a pinned read reached stays allocated until the pin drops, which
/// epoch reclamation guarantees and the proof does not model; the reference lives for
/// `'a`, which the caller ties to its pin.
///
/// # Safety
///
/// `ptr` stays allocated for `'a`: a reader's pin or the writer's list holds its segment.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(value =>
	with
		Tracked(perm): Tracked<&Frozen<PointsTo<X>>>
	requires
		perm@.ptr() == ptr,
		perm@.is_init(),
	ensures
		*value == perm@.value(),
))]
unsafe fn pinned<'a, X>(ptr: *mut X) -> &'a X {
	// SAFETY: initialized, per the permission, and alive for `'a`, per the caller.
	unsafe { &*ptr }
}

/// TRUSTED: `vstd::raw_ptr::ptr_mut_write`, with its contract, which plain builds can't
/// call without `vstd`.
///
/// # Safety
///
/// `ptr` is allocated and aligned for an `X`, and nothing else reads or writes it.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(
	with
		Tracked(perm): Tracked<&mut PointsTo<X>>
	requires
		old(perm).ptr() == ptr,
	ensures
		final(perm).ptr() == ptr,
		final(perm).is_init(),
		final(perm).value() == value,
	opens_invariants none
	no_unwind
))]
#[inline]
unsafe fn write<X>(ptr: *mut X, value: X) {
	// SAFETY: allocated, aligned, and exclusive, per the caller.
	unsafe { ptr.write(value) }
}

/// Fail loud once the index space is spent: the next segment's indices would pass
/// `u64::MAX`.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn exhausted() -> ! {
	panic!("log index overflow")
}

/// Bytes a log's shared state occupies.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
const fn shared_heap<T>() -> usize {
	crate::arc_heap::<Shared<T>>()
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> Segment<T> {
	/// TRUSTED: allocate a segment of `capacity` slots, the header first, and hand out the
	/// permission for each.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	#[cfg_attr(verus_keep_ghost, verus_spec(segment =>
		with
			-> perms: Tracked<(PointsTo<Self>, Slots<T>)>
		ensures
			perms@.0.ptr() == segment.as_ptr(),
			perms@.0.is_uninit(),
			forall|at: nat| at < capacity ==> {
				&&& #[trigger] perms@.1.contains_key(at)
				&&& perms@.1[at].ptr() == slot_ptr(segment.as_ptr(), at as int)
				&&& perms@.1[at].is_uninit()
			},
	))]
	fn allocate(capacity: usize) -> NonNull<Self> {
		let layout = Self::layout(capacity);
		// SAFETY: the header gives the layout a non-zero size.
		let Some(segment) = NonNull::new(unsafe { alloc::alloc(layout) }.cast::<Self>()) else {
			alloc::handle_alloc_error(layout);
		};
		proof_with!(|= Tracked::assume_new());
		segment
	}

	/// An empty segment of `capacity` slots from `start`.
	#[cfg_attr(verus_keep_ghost, verus_spec(segment =>
		with
			-> fresh: Tracked<Fresh<T>>
		requires
			1 <= capacity <= MAX_SEGMENT,
			start + capacity <= u64::MAX,
		ensures
			fresh@.header.ptr() == segment.as_ptr(),
			fresh@.header.is_init(),
			fresh@.header.value().wf(),
			fresh@.header.value().start == start,
			fresh@.header.value().capacity == capacity,
			fresh@.filled.id() == fresh@.header.value().filled.id(),
			fresh@.filled.value() == 0,
			fresh@.next.id() == fresh@.header.value().next.id(),
			fresh@.next.value()@.addr == 0,
			forall|at: nat| at < capacity ==> {
				&&& #[trigger] fresh@.slots.contains_key(at)
				&&& fresh@.slots[at].ptr() == slot_ptr(segment.as_ptr(), at as int)
				&&& fresh@.slots[at].is_uninit()
			},
	))]
	fn new(start: u64, capacity: usize) -> NonNull<Self> {
		proof_with!(=> Tracked(perms));
		let segment = Self::allocate(capacity);
		proof_with!(=> Tracked(filled_perm));
		let filled = atomic::Usize::new(0);
		proof_with!(=> Tracked(next_perm));
		let next = atomic::Ptr::new(ptr::null_mut());
		proof_decl! {
			let tracked (mut header, slots) = perms;
		}
		let value = Self {
			start,
			capacity,
			filled,
			taken: AtomicUsize::new(0),
			owners: AtomicUsize::new(1),
			next,
			slots: [],
		};
		// SAFETY: the header of the allocation just made, which no one else holds yet.
		unsafe {
			proof_with!(Tracked(&mut header));
			write(segment.as_ptr(), value);
		}
		proof_decl! {
			let tracked fresh = Fresh { header, filled: filled_perm, next: next_perm, slots };
		}
		proof_with!(|= Tracked(fresh));
		segment
	}

	/// TRUSTED: the slot at `at`, derived from the allocation's pointer so it may reach past
	/// the header.
	///
	/// # Safety
	///
	/// `segment` is live and `at` is below its capacity.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	#[cfg_attr(verus_keep_ghost, verus_spec(slot =>
		with
			Tracked(header): Tracked<&Frozen<PointsTo<Self>>>
		requires
			header@.ptr() == segment.as_ptr(),
			header@.is_init(),
			at < header@.value().capacity,
		ensures
			slot == slot_ptr(segment.as_ptr(), at as int),
	))]
	unsafe fn slot(segment: NonNull<Self>, at: usize) -> *mut T {
		// SAFETY: in bounds of the allocation, per the caller, and `MaybeUninit` and
		// `UnsafeCell` share their content's layout.
		unsafe {
			ptr::addr_of!((*segment.as_ptr()).slots)
				.cast::<Slot<T>>()
				.add(at)
				.cast_mut()
				.cast::<T>()
		}
	}

	/// The header of a segment a reader reached.
	///
	/// # Safety
	///
	/// `segment` stays live for `'a`.
	#[cfg_attr(verus_keep_ghost, verus_spec(header =>
		with
			Tracked(perm): Tracked<&Frozen<PointsTo<Self>>>
		requires
			perm@.ptr() == segment.as_ptr(),
			perm@.is_init(),
		ensures
			*header == perm@.value(),
	))]
	unsafe fn header<'a>(segment: NonNull<Self>) -> &'a Self {
		// SAFETY: live for `'a`, per the caller.
		unsafe {
			proof_with!(Tracked(perm));
			pinned(segment.as_ptr())
		}
	}

	/// Heap a segment of `capacity` slots occupies, as [`Self::heap`].
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn bytes(capacity: usize) -> usize {
		Self::heap(capacity)
	}

	/// The written entry at `index`.
	///
	/// # Safety
	///
	/// `segment` stays live for `'a`, `index` is in its range, and the entry at `index` was
	/// written before this and is not dropped for `'a`.
	#[cfg_attr(verus_keep_ghost, verus_spec(entry =>
		with
			Tracked(header): Tracked<&Frozen<PointsTo<Self>>>,
			Tracked(slot): Tracked<&Frozen<PointsTo<T>>>,
		requires
			header@.ptr() == segment.as_ptr(),
			header@.is_init(),
			header@.value().start <= index < header@.value().start + header@.value().capacity,
			slot@.ptr() == slot_ptr(segment.as_ptr(), index - header@.value().start),
			slot@.is_init(),
		ensures
			*entry == slot@.value(),
	))]
	unsafe fn get<'a>(segment: NonNull<Self>, index: u64) -> &'a T {
		// SAFETY: live for `'a`, per the caller.
		let first = unsafe {
			proof_with!(Tracked(header));
			Self::header(segment)
		};
		let at = (index - first.start) as usize;
		// SAFETY: live and `index` in range, per the caller.
		let slot_at = unsafe {
			proof_with!(Tracked(header));
			Self::slot(segment, at)
		};
		// SAFETY: written, and live and undropped for `'a`, per the caller.
		unsafe {
			proof_with!(Tracked(slot));
			pinned(slot_at)
		}
	}
}

#[cfg(verus_keep_ghost)]
verus! {

/// What the writer has published, as the proof sees it: the committed end, the eviction
/// base, the first segment a reader may start from, each segment it allocated, by an id
/// that is never reused and counts up in allocation order, and how many steps the
/// history holds.
ghost struct View<T> {
	end: u64,
	base: u64,
	head: Option<nat>,
	segments: Map<nat, SegmentView<T>>,
	ids: nat,
	steps: nat,
}

ghost struct SegmentView<T> {
	ptr: *mut Segment<T>,
	header: Segment<T>,
	filled: usize,
	next: Option<nat>,
}

/// What readers can learn of the log at one step of its history: the eviction base, the
/// committed end, and the id of the oldest live segment (every id below it is retired).
/// Each only grows.
pub ghost struct Snap {
	/// Entries below it are evicted.
	pub base: u64,
	/// Entries below it are committed.
	pub end: u64,
	/// Segments with a smaller id are retired.
	pub live: nat,
}

impl Snap {
	/// No field of `self` exceeds `other`'s: `self` could come before it.
	pub open spec fn le(self, other: Snap) -> bool {
		&&& self.base <= other.base
		&&& self.end <= other.end
		&&& self.live <= other.live
	}
}

/// A lasting witness that the log was at `Snap` after its `nat`th step: each store to
/// `base`, `end`, or `head` that changes a [`Snap`] adds one.
pub type Stamp = GhostPersistentPointsTo<nat, Snap>;

impl<T> View<T> {
	/// The oldest live segment, or the next id when there is none.
	spec fn live(self) -> nat {
		match self.head {
			Some(head) => head,
			None => self.ids,
		}
	}

	spec fn snap(self) -> Snap {
		Snap { base: self.base, end: self.end, live: self.live() }
	}

	/// A segment linked to a successor is full, and the successor is the next id and
	/// starts where it ends.
	spec fn linked(self, id: nat) -> bool {
		let segment = self.segments[id];
		match segment.next {
			None => true,
			Some(next) => {
				&&& next == id + 1
				&&& self.segments.contains_key(next)
				&&& self.segments[next].header.start == segment.header.start + segment.header.capacity
				&&& segment.filled == segment.header.capacity
			},
		}
	}

	/// The live segments, ids `live()..ids`, form one chain from the head, which starts
	/// at or below the base, to the tail, whose written slots reach the end. So every
	/// index in `base..end` is written in the live segment whose range holds it.
	#[verifier::opaque]
	spec fn chain_ok(self) -> bool {
		&&& self.live() <= self.ids
		&&& forall|id: nat| #[trigger] self.segments.contains_key(id) <==> id < self.ids
		&&& forall|id: nat| #[trigger] self.segments.contains_key(id) ==> self.linked(id)
		&&& forall|id: nat| self.live() <= id && id + 1 < self.ids ==> (#[trigger] self.segments[id]).next is Some
		&&& if self.live() < self.ids {
			let tail = self.segments[(self.ids - 1) as nat];
			&&& tail.next is None
			&&& self.segments[self.live()].header.start <= self.base
			&&& self.end <= self.base || self.end <= tail.header.start + tail.filled
		} else {
			self.end <= self.base
		}
	}
}

/// The history holds a step for each of `view`'s, the last one now, none past it. A
/// retired tail, the last segment evicted with every entry, was retired at an end no
/// smaller than that of any step it was live at: so a reader that reached it from a
/// step at which `index` was committed finds `index` evicted.
#[verifier::opaque]
spec fn recorded<T>(history: Map<nat, Snap>, view: View<T>) -> bool {
	&&& view.steps > 0
	&&& forall|step: nat| #[trigger] history.contains_key(step) <==> step < view.steps
	&&& history[(view.steps - 1) as nat] == view.snap()
	&&& forall|step: nat| #[trigger] history.contains_key(step) ==> history[step].le(view.snap())
	&&& forall|step: nat, id: nat|
		#![trigger history[step], view.segments[id]]
		history.contains_key(step) && history[step].live <= id < view.live() && view.segments[id].next is None
			==> history[step].end <= view.base
}

/// A store that changes no [`Snap`] keeps the history.
proof fn kept<T>(history: Map<nat, Snap>, before: View<T>, after: View<T>)
	requires
		recorded(history, before),
		after.steps == before.steps,
		after.snap() == before.snap(),
		forall|id: nat| id < before.live() ==> #[trigger] after.segments[id] == before.segments[id],
	ensures
		recorded(history, after),
{
	reveal(recorded);
	assert forall|step: nat, id: nat|
		#![trigger history[step], after.segments[id]]
		history.contains_key(step) && history[step].live <= id < after.live() && after.segments[id].next is None
			implies history[step].end <= after.base by {
		assert(after.segments[id] == before.segments[id]);
	}
}

/// A store that grows the [`Snap`] adds a step, provided a tail it retires goes at an
/// end the base covers.
proof fn advanced<T>(history: Map<nat, Snap>, before: View<T>, after: View<T>)
	requires
		recorded(history, before),
		after.steps == before.steps + 1,
		before.snap().le(after.snap()),
		forall|id: nat| id < before.live() ==> #[trigger] after.segments[id] == before.segments[id],
		forall|id: nat| before.live() <= id < after.live() && (#[trigger] after.segments[id]).next is None
			==> after.end <= after.base,
	ensures
		recorded(history.insert(before.steps, after.snap()), after),
{
	reveal(recorded);
	let next = history.insert(before.steps, after.snap());
	assert forall|step: nat| #[trigger] next.contains_key(step) <==> step < after.steps by {
		if step < before.steps {
			assert(history.contains_key(step));
		}
	}
	assert forall|step: nat| #[trigger] next.contains_key(step) implies next[step].le(after.snap()) by {
		if step != before.steps {
			assert(history.contains_key(step));
		}
	}
	assert forall|step: nat, id: nat|
		#![trigger next[step], after.segments[id]]
		next.contains_key(step) && next[step].live <= id < after.live() && after.segments[id].next is None
			implies next[step].end <= after.base by {
		if step != before.steps {
			assert(history.contains_key(step));
			assert(history[step].le(before.snap()));
			if id < before.live() {
				assert(after.segments[id] == before.segments[id]);
				assert(history[step].end <= before.base);
			}
		}
	}
}

/// Which atomics and ghost resources a log's ledger tracks.
ghost struct Key {
	head: int,
	end: int,
	base: int,
	view: Loc,
	registry: Loc,
	history: Loc,
}

/// Everything readers share, held in one invariant that each atomic access opens: the
/// permission for every atomic, a frozen copy of each segment's header and each written
/// slot, the history of what readers could observe, and the half of the writer's view
/// that keeps the ledger in step with it.
tracked struct Ledger<T> {
	head: atomic::PtrPerm<Segment<T>>,
	end: atomic::U64Perm,
	base: atomic::U64Perm,
	headers: Map<nat, Frozen<PointsTo<Segment<T>>>>,
	filled: Map<nat, atomic::UsizePerm>,
	next: Map<nat, atomic::PtrPerm<Segment<T>>>,
	slots: Map<(nat, nat), Frozen<PointsTo<T>>>,
	/// Each segment's pointer and header, for good: what lets a reader holding a segment
	/// between two accesses find it in the ledger again.
	registry: GhostMapAuth<nat, (*mut Segment<T>, Segment<T>)>,
	marks: Map<nat, Mark<T>>,
	/// Each step's [`Snap`], for good: what lets a reader relate what it saw at one
	/// access to what it sees at a later one.
	history: GhostMapAuth<nat, Snap>,
	/// The last step, for readers to copy.
	now: Stamp,
	view: GhostVar<View<T>>,
}

struct LedgerPred;

impl<T> InvariantPredicate<Key, Ledger<T>> for LedgerPred {
	closed spec fn inv(key: Key, ledger: Ledger<T>) -> bool {
		let view = ledger.view@;
		&&& ledger.head.id() == key.head
		&&& ledger.end.id() == key.end
		&&& ledger.base.id() == key.base
		&&& ledger.view.id() == key.view
		&&& ledger.registry.id() == key.registry
		&&& ledger.history.id() == key.history
		&&& ledger.now.id() == key.history
		&&& ledger.end.value() == view.end
		&&& ledger.base.value() == view.base
		&&& match view.head {
			None => ledger.head.value()@.addr == 0,
			Some(id) => view.segments.contains_key(id) && ledger.head.value() == view.segments[id].ptr,
		}
		&&& view.chain_ok()
		&&& recorded(ledger.history@, view)
		&&& ledger.now@ == ((view.steps - 1) as nat, view.snap())
		&&& ledger.registry@.dom() == view.segments.dom()
		&&& forall|id: nat| #[trigger] view.segments.contains_key(id) ==> segment_inv(ledger, id)
	}
}

/// Segment `id`'s part of the ledger: its header and atomics match the writer's view,
/// and every slot below `filled` is written.
spec fn segment_inv<T>(ledger: Ledger<T>, id: nat) -> bool {
	let view = ledger.view@;
	let segment = view.segments[id];
	&&& segment.ptr@.addr != 0
	&&& ledger.registry@[id] == (segment.ptr, segment.header)
	&&& ledger.marks.contains_key(id)
	&&& ledger.marks[id].id() == ledger.registry.id()
	&&& ledger.marks[id]@ == (id, (segment.ptr, segment.header))
	&&& ledger.headers.contains_key(id)
	&&& ledger.headers[id]@.ptr() == segment.ptr
	&&& ledger.headers[id]@.is_init()
	&&& ledger.headers[id]@.value() == segment.header
	&&& segment.header.wf()
	&&& ledger.filled.contains_key(id)
	&&& ledger.filled[id].id() == segment.header.filled.id()
	&&& ledger.filled[id].value() == segment.filled
	&&& segment.filled <= segment.header.capacity
	&&& ledger.next.contains_key(id)
	&&& ledger.next[id].id() == segment.header.next.id()
	&&& match segment.next {
		None => ledger.next[id].value()@.addr == 0,
		Some(next) => view.segments.contains_key(next) && ledger.next[id].value() == view.segments[next].ptr,
	}
	&&& forall|at: nat| at < segment.filled ==> {
		&&& #[trigger] ledger.slots.contains_key((id, at))
		&&& ledger.slots[(id, at)]@.ptr() == slot_ptr(segment.ptr, at as int)
		&&& ledger.slots[(id, at)]@.is_init()
	}
}

/// Add a step for the view the ledger now holds, which grew `before`'s [`Snap`].
proof fn record<T>(tracked ledger: &mut Ledger<T>, before: View<T>)
	requires
		recorded(old(ledger).history@, before),
		old(ledger).view@.steps == before.steps + 1,
		before.snap().le(old(ledger).view@.snap()),
		forall|id: nat| id < before.live() ==> #[trigger] old(ledger).view@.segments[id] == before.segments[id],
		forall|id: nat|
			before.live() <= id < old(ledger).view@.live() && (#[trigger] old(ledger).view@.segments[id]).next is None
				==> old(ledger).view@.end <= old(ledger).view@.base,
	ensures
		recorded(final(ledger).history@, final(ledger).view@),
		final(ledger).history.id() == old(ledger).history.id(),
		final(ledger).now.id() == old(ledger).history.id(),
		final(ledger).now@ == (before.steps, final(ledger).view@.snap()),
		final(ledger).view == old(ledger).view,
		final(ledger).head == old(ledger).head,
		final(ledger).end == old(ledger).end,
		final(ledger).base == old(ledger).base,
		final(ledger).headers == old(ledger).headers,
		final(ledger).filled == old(ledger).filled,
		final(ledger).next == old(ledger).next,
		final(ledger).slots == old(ledger).slots,
		final(ledger).registry == old(ledger).registry,
		final(ledger).marks == old(ledger).marks,
{
	reveal(recorded);
	let ghost after = ledger.view@;
	advanced(ledger.history@, before, after);
	ledger.now = ledger.history.insert(before.steps, after.snap()).persist();
}

/// The ledger's last step, which is no earlier than `since`, a step the ledger recorded.
proof fn stamp<T>(tracked ledger: &Ledger<T>, key: Key, tracked since: &Stamp) -> (tracked now: Stamp)
	requires
		LedgerPred::inv(key, *ledger),
		since.id() == key.history,
	ensures
		now.id() == key.history,
		now@ == ((ledger.view@.steps - 1) as nat, ledger.view@.snap()),
		since@.0 <= now@.0,
		ledger.history@.contains_key(since@.0),
		ledger.history@[since@.0] == since@.1,
		since@.1.le(ledger.view@.snap()),
{
	reveal(recorded);
	since.agree(&ledger.history);
	assert(ledger.history@.contains_key(since@.0));
	ledger.now.duplicate()
}

/// A store that leaves every segment as it was keeps each one's part of the ledger.
proof fn unmoved<T>(before: Ledger<T>, after: Ledger<T>)
	requires
		forall|id: nat| #[trigger] before.view@.segments.contains_key(id) ==> segment_inv(before, id),
		after.view@.segments == before.view@.segments,
		after.registry == before.registry,
		after.marks == before.marks,
		after.headers == before.headers,
		after.filled == before.filled,
		after.next == before.next,
		after.slots == before.slots,
	ensures
		forall|id: nat| #[trigger] after.view@.segments.contains_key(id) ==> segment_inv(after, id),
{
	assert forall|id: nat| #[trigger] after.view@.segments.contains_key(id) implies segment_inv(after, id) by {
		assert(segment_inv(before, id));
	}
}

/// A segment someone reached, with what it needs to find it in the ledger again.
tracked struct Reached<T> {
	ghost id: nat,
	header: Frozen<PointsTo<Segment<T>>>,
	mark: Mark<T>,
}

impl<T> Reached<T> {
	spec fn wf_at(&self, key: Key, ptr: *mut Segment<T>) -> bool {
		&&& self.header@.ptr() == ptr
		&&& self.header@.is_init()
		&&& self.header@.value().wf()
		&&& self.mark.id() == key.registry
		&&& self.mark@ == (self.id, (ptr, self.header@.value()))
	}

	spec fn wf(&self, key: Key, segment: NonNull<Segment<T>>) -> bool {
		self.wf_at(key, segment.as_ptr())
	}

	proof fn copy(tracked &self) -> (tracked copy: Self)
		ensures
			forall|key: Key, ptr: *mut Segment<T>| self.wf_at(key, ptr) ==> copy.wf_at(key, ptr),
			copy.id == self.id,
			copy.header@ == self.header@,
	{
		Reached { id: self.id, header: self.header.clone(), mark: self.mark.duplicate() }
	}

	/// Segment `id` as the ledger holds it.
	proof fn of(tracked ledger: &Ledger<T>, key: Key, id: nat) -> (tracked reached: Self)
		requires
			LedgerPred::inv(key, *ledger),
			ledger.view@.segments.contains_key(id),
		ensures
			reached.id == id,
			reached.wf_at(key, ledger.view@.segments[id].ptr),
			reached.header@.value() == ledger.view@.segments[id].header,
	{
		assert(segment_inv(*ledger, id));
		Reached { id, header: ledger.headers.tracked_borrow(id).clone(), mark: ledger.marks.tracked_borrow(id).duplicate() }
	}

	/// What the ledger holds for the segment this reached.
	proof fn find(tracked &self, tracked ledger: &Ledger<T>, key: Key, ptr: *mut Segment<T>)
		requires
			LedgerPred::inv(key, *ledger),
			self.wf_at(key, ptr),
		ensures
			ledger.view@.segments.contains_key(self.id),
			segment_inv(*ledger, self.id),
			ledger.view@.segments[self.id].ptr == ptr,
			ledger.view@.segments[self.id].header == self.header@.value(),
	{
		self.mark.agree(&ledger.registry);
		assert(ledger.registry@.contains_key(self.id));
		assert(segment_inv(*ledger, self.id));
	}
}

spec const LEDGER: int = 0;

impl<T> Shared<T> {
	spec fn key(&self) -> Key {
		self.ledger@.constant()
	}

	spec fn wf(&self) -> bool {
		&&& self.key().head == self.head.id()
		&&& self.key().end == self.end.id()
		&&& self.key().base == self.base.id()
		&&& self.ledger@.namespace() == LEDGER
	}
}

/// The writer's ghost state: its half of the view, each live segment, and the tail's
/// unwritten slots.
tracked struct Pen<T> {
	view: GhostVarAuth<View<T>>,
	ghost ids: Seq<nat>,
	live: Map<nat, Reached<T>>,
	unwritten: Slots<T>,
}

/// The view once the writer adds a segment at `ptr`, linked from `link` or, without one,
/// published as the head.
spec fn registered<T>(view: View<T>, ptr: *mut Segment<T>, header: Segment<T>, link: Option<nat>) -> View<T> {
	let id = view.ids;
	let segments = view.segments.insert(id, SegmentView { ptr, header, filled: 0, next: None });
	match link {
		Some(tail) => View {
			segments: segments.insert(tail, SegmentView { next: Some(id), ..segments[tail] }),
			ids: id + 1,
			..view
		},
		None => View { head: Some(id), segments, ids: id + 1, ..view },
	}
}

/// A segment the writer adds after the tail, starting at the end, extends the chain.
proof fn chained<T>(view: View<T>, ptr: *mut Segment<T>, header: Segment<T>, link: Option<nat>)
	requires
		view.chain_ok(),
		header.start == view.end,
		match link {
			Some(tail) => {
				&&& tail + 1 == view.ids
				&&& view.live() <= tail
				&&& view.segments[tail].filled == view.segments[tail].header.capacity
				&&& header.start == view.segments[tail].header.start + view.segments[tail].header.capacity
			},
			None => view.live() == view.ids,
		},
	ensures
		registered(view, ptr, header, link).chain_ok(),
		registered(view, ptr, header, link).snap() == view.snap(),
		forall|n: nat| #[trigger] view.segments.contains_key(n) <==> n < view.ids,
		forall|n: nat| n < view.live() ==> #[trigger] registered(view, ptr, header, link).segments[n] == view.segments[n],
{
	reveal(View::chain_ok);
	let id = view.ids;
	let after = registered(view, ptr, header, link);
	assert(after.live() == view.live());
	assert forall|n: nat| #[trigger] after.segments.contains_key(n) <==> n < after.ids by {
		if n < view.ids {
			assert(view.segments.contains_key(n));
		}
	}
	assert forall|n: nat| #[trigger] after.segments.contains_key(n) implies after.linked(n) by {
		if n != id && link != Some(n) {
			assert(view.segments.contains_key(n));
			assert(view.linked(n));
			if let Some(m) = view.segments[n].next {
				assert(view.segments.contains_key(m));
				assert(m != id);
			}
		}
	}
	assert forall|n: nat| after.live() <= n && n + 1 < after.ids implies (#[trigger] after.segments[n]).next is Some by {
		if n + 1 < view.ids {
			assert(view.segments[n].next is Some);
		}
	}
}

/// Moving the head to `head`, past segments whose written entries the base covers,
/// keeps the chain; it retires the tail only once the base covers the end.
proof fn retired<T>(view: View<T>, after: View<T>)
	requires
		view.chain_ok(),
		after.segments == view.segments,
		after.ids == view.ids,
		after.base == view.base,
		after.end == view.end,
		match after.head {
			Some(head) => {
				&&& view.live() < head < view.ids
				&&& view.segments[(head - 1) as nat].header.start + view.segments[(head - 1) as nat].filled <= view.base
			},
			None => view.end <= view.base,
		},
	ensures
		after.chain_ok(),
		view.live() <= after.live(),
		forall|n: nat| view.live() <= n < after.live() && (#[trigger] view.segments[n]).next is None
			==> view.end <= view.base,
{
	reveal(View::chain_ok);
	if let Some(head) = after.head {
		let last = (head - 1) as nat;
		assert(view.segments[last].next is Some);
		assert(view.segments.contains_key(last));
		assert(view.linked(last));
	}
	assert forall|n: nat| after.live() <= n && n + 1 < after.ids implies (#[trigger] after.segments[n]).next is Some by {
		assert(view.segments[n].next is Some);
	}
	assert forall|n: nat| view.live() <= n < after.live() && (#[trigger] view.segments[n]).next is None implies view.end <= view.base by {
		if n + 1 < view.ids {
			assert(view.segments[n].next is Some);
		}
	}
}

/// Storing a larger base, or an end the base covers or the tail's written slots reach,
/// keeps the chain.
proof fn stored<T>(view: View<T>, after: View<T>)
	requires
		view.chain_ok(),
		after.segments == view.segments,
		after.ids == view.ids,
		after.head == view.head,
		view.base <= after.base,
		after.end == view.end || after.end <= after.base || {
			&&& view.live() < view.ids
			&&& after.end <= view.segments[(view.ids - 1) as nat].header.start + view.segments[(view.ids - 1) as nat].filled
		},
	ensures
		after.chain_ok(),
{
	reveal(View::chain_ok);
}

/// Publishing more of the tail's slots keeps the chain.
proof fn wrote<T>(view: View<T>, id: nat, filled: usize)
	requires
		view.chain_ok(),
		view.live() <= id,
		id + 1 == view.ids,
		view.segments[id].filled <= filled,
	ensures
		(View { segments: view.segments.insert(id, SegmentView { filled, ..view.segments[id] }), ..view }).chain_ok(),
{
	reveal(View::chain_ok);
	let after = View { segments: view.segments.insert(id, SegmentView { filled, ..view.segments[id] }), ..view };
	assert(view.segments.contains_key(id));
	assert forall|n: nat| #[trigger] after.segments.contains_key(n) implies after.linked(n) by {
		assert(view.segments.contains_key(n));
		assert(view.linked(n));
	}
	assert forall|n: nat| after.live() <= n && n + 1 < after.ids implies (#[trigger] after.segments[n]).next is Some by {
		assert(view.segments[n].next is Some);
	}
}

/// The ledger, `before` the store that links a new segment at `ptr` from `link` or
/// publishes it as the head, plus that store, gains the segment.
proof fn register<T>(
	tracked ledger: &mut Ledger<T>,
	tracked auth: &mut GhostVarAuth<View<T>>,
	key: Key,
	before: Ledger<T>,
	ptr: *mut Segment<T>,
	tracked header: Frozen<PointsTo<Segment<T>>>,
	tracked filled: atomic::UsizePerm,
	tracked next: atomic::PtrPerm<Segment<T>>,
	link: Option<nat>,
) -> (tracked added: Reached<T>)
	requires
		LedgerPred::inv(key, before),
		old(auth).id() == key.view,
		old(auth)@ == before.view@,
		header@.ptr() == ptr,
		header@.is_init(),
		header@.value().wf(),
		filled.id() == header@.value().filled.id(),
		filled.value() == 0,
		next.id() == header@.value().next.id(),
		next.value()@.addr == 0,
		old(ledger).view == before.view,
		old(ledger).registry == before.registry,
		old(ledger).marks == before.marks,
		old(ledger).headers == before.headers,
		old(ledger).filled == before.filled,
		old(ledger).slots == before.slots,
		old(ledger).end == before.end,
		old(ledger).base == before.base,
		old(ledger).history == before.history,
		old(ledger).now == before.now,
		header@.value().start == before.view@.end,
		match link {
			Some(tail) => {
				&&& tail + 1 == before.view@.ids
				&&& before.view@.live() <= tail
				&&& before.view@.segments[tail].filled == before.view@.segments[tail].header.capacity
				&&& header@.value().start == before.view@.segments[tail].header.start + before.view@.segments[tail].header.capacity
				&&& old(ledger).head == before.head
				&&& old(ledger).next.dom() == before.next.dom()
				&&& forall|id: nat| id != tail ==> old(ledger).next[id] == before.next[id]
				&&& old(ledger).next[tail].id() == before.next[tail].id()
				&&& old(ledger).next[tail].value() == ptr
			},
			None => {
				&&& before.view@.live() == before.view@.ids
				&&& old(ledger).next == before.next
				&&& old(ledger).head.id() == before.head.id()
				&&& old(ledger).head.value() == ptr
			},
		},
	ensures
		LedgerPred::inv(key, *final(ledger)),
		final(auth).id() == key.view,
		final(auth)@ == registered(before.view@, ptr, header@.value(), link),
		final(auth)@.chain_ok(),
		added.id == before.view@.ids,
		added.wf_at(key, ptr),
		added.header@ == header@,
{
	let ghost view = before.view@;
	let ghost id = view.ids;
	let ghost new_view = registered(view, ptr, header@.value(), link);
	chained(view, ptr, header@.value(), link);
	assert(forall|n: nat| #[trigger] view.segments.contains_key(n) ==> n < id);
	kept(before.history@, view, new_view);
	header.borrow().is_nonnull();
	let tracked mark = ledger.registry.insert(id, (ptr, header@.value())).persist();
	ledger.marks.tracked_insert(id, mark.duplicate());
	ledger.headers.tracked_insert(id, header.clone());
	ledger.filled.tracked_insert(id, filled);
	ledger.next.tracked_insert(id, next);
	auth.update(&mut ledger.view, new_view);
	assert forall|i: nat| #[trigger] new_view.segments.contains_key(i) implies segment_inv(*ledger, i) by {
		if i == id {
			assert(new_view.segments[i].next is None);
			assert(new_view.segments[i].filled == 0);
			let seg = new_view.segments[i];
			assert(ledger.registry@[i] == (seg.ptr, seg.header));
			assert(ledger.marks.contains_key(i));
			assert(ledger.marks[i].id() == ledger.registry.id());
			assert(ledger.marks[i]@ == (i, (seg.ptr, seg.header)));
			assert(ledger.headers[i]@.ptr() == seg.ptr);
			assert(ledger.headers[i]@.value() == seg.header);
			assert(ledger.filled[i].id() == seg.header.filled.id());
			assert(ledger.next[i].id() == seg.header.next.id());
			assert(ledger.next[i].value()@.addr == 0);
			assert(segment_inv(*ledger, i));
		} else {
			assert(view.segments.contains_key(i));
			assert(segment_inv(before, i));
			assert(ledger.registry@[i] == before.registry@[i]);
			assert(ledger.marks[i] == before.marks[i]);
			assert(ledger.headers[i] == before.headers[i]);
			assert(ledger.filled[i] == before.filled[i]);
			assert(new_view.segments[i].filled == view.segments[i].filled);
			assert(new_view.segments[i].header == view.segments[i].header);
			assert(new_view.segments[i].ptr == view.segments[i].ptr);
			assert(ledger.slots == before.slots);
			assert(ledger.registry.id() == before.registry.id());
			if link == Some(i) {
				assert(ledger.next[i].value() == ptr);
				assert(ledger.next[i].id() == before.next[i].id());
				assert(ledger.slots == before.slots);
				assert(segment_inv(*ledger, i));
			} else {
				assert(new_view.segments[i].next == view.segments[i].next);
				assert(ledger.next[i] == before.next[i]);
				if let Some(n) = view.segments[i].next {
					assert(view.segments.contains_key(n));
					assert(n != id);
					assert(new_view.segments[n].ptr == view.segments[n].ptr);
				}
				assert(segment_inv(*ledger, i));
			}
		}
	}
	assert(ledger.registry@.dom() =~= new_view.segments.dom());
	Reached { id, header, mark }
}

} // verus!

/// The state a writer and its readers share.
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct Shared<T> {
	/// One past the last committed entry, Release-stored after its slot is written. Only
	/// the writer stores it.
	end: atomic::U64,
	/// Entries below this are evicted. Only the writer stores it, before retiring the
	/// segments it passes.
	base: atomic::U64,
	/// The oldest live segment, where a reader without a usable segment starts.
	head: atomic::Ptr<Segment<T>>,
	#[cfg(verus_keep_ghost_body)]
	ledger: Tracked<AtomicInvariant<Key, Ledger<T>, LedgerPred>>,
	#[cfg(test)]
	collector: Option<epoch::Collector>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> Shared<T> {
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn pin(&self) -> epoch::Guard {
		#[cfg(test)]
		if let Some(collector) = &self.collector {
			return collector.register().pin();
		}
		epoch::pin()
	}
}

/// Appends entries to a log and evicts them from its front.
///
/// Not `Clone`: appends take `&mut self`, so one writer orders them.
#[cfg_attr(verus_keep_ghost, verus_verify(reject_recursive_types(T)))]
pub struct Writer<T: Send + Sync + 'static> {
	shared: Arc<Shared<T>>,
	/// The live segments, oldest first. The last is the one the next entry goes into,
	/// until it fills. Inline while there is one, which is all most logs hold.
	segments: SmallVec<[NonNull<Segment<T>>; 1]>,
	/// Bytes of the shared state and the live segments, excluding `segments` itself.
	heap: usize,
	#[cfg(verus_keep_ghost_body)]
	pen: Tracked<Pen<T>>,
}

#[cfg(verus_keep_ghost)]
verus! {

impl<T: Send + Sync + 'static> Writer<T> {
	closed spec fn key(&self) -> Key {
		self.shared.key()
	}

	closed spec fn view(&self) -> View<T> {
		self.pen@.view@
	}

	/// The segment the list holds at `i`, as the writer's view sees it.
	closed spec fn live(&self, i: int) -> SegmentView<T> {
		self.view().segments[self.pen@.ids[i]]
	}

	/// The committed end, as the writer's view holds it.
	pub closed spec fn committed(&self) -> u64 {
		self.view().end
	}

	/// The base, as the writer's view holds it.
	pub closed spec fn spec_base(&self) -> u64 {
		self.view().base
	}

	/// The tail has a slot for the next entry.
	pub closed spec fn has_room(&self) -> bool {
		let list = items(&self.segments);
		&&& list.len() > 0
		&&& self.view().end < self.live(list.len() - 1).header.start + self.live(list.len() - 1).header.capacity
	}

	/// The listed segment at `i` is in the view, as the writer's copy has it, and holds
	/// nothing past the end.
	closed spec fn listed_at(&self, i: int) -> bool {
		let view = self.view();
		let list = items(&self.segments);
		let id = self.pen@.ids[i];
		&&& view.segments.contains_key(id)
		&&& self.pen@.live.contains_key(id)
		&&& self.pen@.live[id].id == id
		&&& self.pen@.live[id].wf(self.key(), list[i])
		&&& view.segments[id].ptr == list[i].as_ptr()
		&&& view.segments[id].header == self.pen@.live[id].header@.value()
		&&& view.segments[id].header.start + view.segments[id].filled <= view.end
	}

	/// The list holds the live segments, oldest first, and the view's chain and base
	/// hold together.
	closed spec fn listed(&self) -> bool {
		&&& self.shared.wf()
		&&& self.pen@.view.id() == self.key().view
		&&& self.pen@.ids.len() == items(&self.segments).len()
		&&& self.view().live() + self.pen@.ids.len() == self.view().ids
		&&& forall|i: int| 0 <= i < self.pen@.ids.len() ==> #[trigger] self.pen@.ids[i] == self.view().live() + i
		&&& forall|i: int| 0 <= i < items(&self.segments).len() ==> #[trigger] self.listed_at(i)
		&&& self.view().chain_ok()
		&&& self.view().base <= self.view().end
	}

	/// The tail, the last listed segment, is the one being written: nothing links past
	/// it, its written slots end at the committed end, and the rest are the writer's.
	closed spec fn tail_ok(&self) -> bool {
		let list = items(&self.segments);
		list.len() > 0 ==> {
			let tail = self.live(list.len() - 1);
			&&& tail.next is None
			&&& tail.header.start + tail.filled == self.view().end
			&&& forall|at: nat| tail.filled <= at < tail.header.capacity ==> {
				&&& #[trigger] self.pen@.unwritten.contains_key(at)
				&&& self.pen@.unwritten[at].ptr() == slot_ptr(tail.ptr, at as int)
				&&& self.pen@.unwritten[at].is_uninit()
			}
		}
	}

	/// The writer's state agrees with what it published.
	pub closed spec fn wf(&self) -> bool {
		self.listed() && self.tail_ok()
	}

	/// `tail_ok` for a tail as given, apart from the larger contexts that fail to
	/// unfold it.
	proof fn tail_from(w: Self, tail: SegmentView<T>)
		requires
			items(&w.segments).len() > 0,
			tail == w.live(items(&w.segments).len() - 1),
			tail.next is None,
			tail.header.start + tail.filled == w.view().end,
			forall|at: nat| tail.filled <= at < tail.header.capacity ==> {
				&&& #[trigger] w.pen@.unwritten.contains_key(at)
				&&& w.pen@.unwritten[at].ptr() == slot_ptr(tail.ptr, at as int)
				&&& w.pen@.unwritten[at].is_uninit()
			},
		ensures
			w.tail_ok(),
	{
	}
}

} // verus!

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T: Send + Sync + 'static> Writer<T> {
	/// An empty log whose first entry gets index `start`.
	#[cfg_attr(verus_keep_ghost, verus_spec(writer =>
		ensures
			writer.wf(),
			writer.spec_base() == start,
			writer.committed() == start,
	))]
	pub fn new(start: u64) -> Self {
		proof_with!(=> Tracked(end_perm));
		let end = atomic::U64::new(start);
		proof_with!(=> Tracked(base_perm));
		let base = atomic::U64::new(start);
		proof_with!(=> Tracked(head_perm));
		let head = atomic::Ptr::new(ptr::null_mut());
		proof_decl! {
			let ghost first = View { end: start, base: start, head: None, segments: Map::empty(), ids: 0, steps: 1 };
			let tracked (view_auth, view) = GhostVarAuth::new(first);
			let tracked (registry, _) = GhostMapAuth::new(Map::empty());
			let tracked (mut history, _) = GhostMapAuth::new(Map::empty());
			let tracked now = history.insert(0, first.snap()).persist();
			let ghost key = Key {
				head: head.id(),
				end: end.id(),
				base: base.id(),
				view: view.id(),
				registry: registry.id(),
				history: history.id(),
			};
			let tracked ledger = Ledger {
				head: head_perm,
				end: end_perm,
				base: base_perm,
				headers: Map::tracked_empty(),
				filled: Map::tracked_empty(),
				next: Map::tracked_empty(),
				slots: Map::tracked_empty(),
				registry,
				marks: Map::tracked_empty(),
				history,
				now,
				view,
			};
		}
		proof! {
			assert(ledger.registry@.dom() =~= ledger.view@.segments.dom());
			reveal(View::chain_ok);
			reveal(recorded);
			assert(first.chain_ok());
			assert(recorded(ledger.history@, first));
		}
		proof_decl! {
			let tracked ledger = AtomicInvariant::new(key, ledger, LEDGER);
			let tracked pen = Pen { view: view_auth, ids: Seq::empty(), live: Map::tracked_empty(), unwritten: Map::tracked_empty() };
		}
		proof_with!(ledger: Tracked(ledger));
		let shared = Shared {
			end,
			base,
			head,
			#[cfg(test)]
			collector: None,
		};
		proof_with!(pen: Tracked(pen));
		Self {
			shared: Arc::new(shared),
			segments: SmallVec::new(),
			heap: shared_heap::<T>(),
		}
	}

	/// A reader of this log.
	#[cfg_attr(verus_keep_ghost, verus_spec(reader =>
		requires
			self.wf(),
		ensures
			reader.wf(),
	))]
	pub fn reader(&self) -> Reader<T> {
		proof_with!(reached: Tracked(None));
		Reader {
			shared: self.shared.clone(),
			hint: None,
		}
	}

	/// One past the last committed entry: the index the next append gets.
	///
	/// Once the last index, `u64::MAX - 1`, is appended, this is `u64::MAX`: the end of
	/// the index space, which no entry can take.
	#[cfg_attr(verus_keep_ghost, verus_spec(end =>
		requires
			self.wf(),
		ensures
			end == self.committed(),
	))]
	pub fn end(&self) -> u64 {
		let end;
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof! { self.pen.borrow().view.agree(&ledger.view); }
			// Relaxed: only this writer stores it.
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.end)))]
			let loaded = self.shared.end.load(Ordering::Relaxed);
			end = loaded;
		});
		end
	}

	/// Allocate the slot the next entry goes into, if there is none, without publishing
	/// anything.
	///
	/// # Panics
	///
	/// With "log index overflow" when there is no slot and [`Self::end`] is already
	/// `u64::MAX`: the index space is spent.
	// Its own solver: a proof this large fails or passes with unrelated queries beside it.
	#[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
	#[cfg_attr(verus_keep_ghost, verus_spec(
		requires
			old(self).wf(),
		ensures
			final(self).wf(),
			final(self).committed() == old(self).committed(),
			final(self).spec_base() == old(self).spec_base(),
			final(self).has_room(),
	))]
	pub fn reserve(&mut self) {
		let end = self.end();
		let list: &[NonNull<Segment<T>>] = &self.segments;
		proof_decl! {
			let ghost tail_id = self.pen@.ids.last();
		}
		proof! {
			assert(list@ == items(&self.segments));
			if list.len() > 0 {
				assert(self.listed_at(list.len() - 1));
			}
		}
		let full = if !list.is_empty() {
			proof_decl! {
				let tracked live = self.pen.borrow().live.tracked_borrow(tail_id);
			}
			// SAFETY: the writer's list holds the segment while `self` is borrowed.
			let tail = unsafe {
				proof_with!(Tracked(&live.header));
				Segment::header(list[list.len() - 1])
			};
			if end < tail.start + tail.capacity as u64 {
				return;
			}
			Some(tail)
		} else {
			None
		};
		let capacity = match full {
			Some(full) => (full.capacity * 2).min(MAX_SEGMENT),
			None => FIRST_SEGMENT,
		};
		// Clamped to the indices left, so every index below `u64::MAX` stays usable.
		let room = u64::MAX - end;
		if room == 0 {
			exhausted();
		}
		let capacity = if capacity as u64 > room {
			room as usize
		} else {
			capacity
		};

		proof_with!(=> Tracked(fresh));
		let segment = Segment::new(end, capacity);
		proof_decl! {
			let tracked Fresh { header, filled, next, slots } = fresh;
			let tracked header = Frozen::new(header);
		}
		let ptr = segment.as_ptr();
		proof_decl! {
			let ghost link = if full.is_some() { Some(tail_id) } else { None };
			let ghost key = self.key();
			let ghost mid = *self;
			let tracked mut added = None;
		}
		match full {
			// Linked before any entry lands in it, so a reader that passes the full tail
			// finds it.
			Some(full) => {
				open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
					proof_decl! {
						let ghost before = ledger;
					}
					proof! {
						self.pen.borrow().view.agree(&ledger.view);
						self.pen.borrow().live.tracked_borrow(tail_id).find(&ledger, key, list[list.len() - 1].as_ptr());
						assert(*full == before.view@.segments[tail_id].header);
						assert(before.next[tail_id].id() == full.next.id());
					}
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(ledger.next.tracked_borrow_mut(tail_id))))]
					full.next.store(ptr, Ordering::Release);
					proof! {
						assert(before.view@.segments.contains_key(tail_id));
						assert(ledger.head == before.head);
						assert(ledger.next.dom() == before.next.dom());
						assert(ledger.next[tail_id].id() == before.next[tail_id].id());
						assert(ledger.next[tail_id].value() == ptr);
						let tracked pen = self.pen.borrow_mut();
						added = Some(register(&mut ledger, &mut pen.view, key, before, ptr, header, filled, next, link));
					}
				});
			}
			// Published before any entry in it, so a reader that sees one can locate it.
			None => {
				open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
					proof_decl! {
						let ghost before = ledger;
					}
					proof! { self.pen.borrow().view.agree(&ledger.view); }
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut ledger.head)))]
					self.shared.head.store(ptr, Ordering::Release);
					proof! {
						let tracked pen = self.pen.borrow_mut();
						added = Some(register(&mut ledger, &mut pen.view, key, before, ptr, header, filled, next, link));
					}
				});
			}
		}
		let bytes = Segment::<T>::bytes(capacity);
		proof! {
			let tracked added = added.tracked_unwrap();
			let tracked pen = self.pen.borrow_mut();
			pen.ids = pen.ids.push(added.id);
			pen.live.tracked_insert(added.id, added);
			pen.unwritten = slots;
			// TRUSTED: a log never counts more bytes than the address space holds.
			assume(self.heap + bytes <= usize::MAX);
		}
		self.heap += bytes;
		self.segments.push(segment);
		proof! {
			let len = items(&self.segments).len();
			let new_id = mid.view().ids;
			assert(self.view() == registered(mid.view(), ptr, self.pen@.live[new_id].header@.value(), link));
			assert(self.pen@.ids.last() == new_id);
			assert(self.view().segments[new_id].ptr == ptr);
			assert forall|i: int| 0 <= i < len implies #[trigger] self.listed_at(i) by {
				if i < len - 1 {
					assert(mid.listed_at(i));
					assert(self.pen@.ids[i] == mid.pen@.ids[i]);
					assert(self.pen@.ids[i] < new_id);
				}
			}
			let tail = self.live(len - 1);
			assert(tail.next is None);
			assert(tail.header.start == end);
			assert(tail.filled == 0);
			assert(tail.header.capacity == capacity);
			assert forall|at: nat| tail.filled <= at < tail.header.capacity implies {
				&&& #[trigger] self.pen@.unwritten.contains_key(at)
				&&& self.pen@.unwritten[at].ptr() == slot_ptr(tail.ptr, at as int)
				&&& self.pen@.unwritten[at].is_uninit()
			} by {
				assert(slots.contains_key(at));
			}
			assert(tail.header.start + tail.filled == self.view().end);
			Self::tail_from(*self, tail);
		}
	}

	/// Append `value` at [`Self::end`], visible to every reader once this returns.
	///
	/// # Panics
	///
	/// With "log index overflow" when [`Self::end`] is already `u64::MAX`: the index
	/// space is spent.
	// Its own solver: a proof this large fails or passes with unrelated queries beside it.
	#[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
	#[cfg_attr(verus_keep_ghost, verus_spec(
		requires
			old(self).wf(),
		ensures
			final(self).wf(),
			final(self).committed() == old(self).committed() + 1,
			final(self).spec_base() == old(self).spec_base(),
	))]
	pub fn push(&mut self, value: T) {
		self.reserve();
		proof_decl! {
			let ghost mid = *self;
		}
		let end = self.end();
		let list: &[NonNull<Segment<T>>] = &self.segments;
		let tail = list[list.len() - 1];
		proof_decl! {
			let ghost id = self.pen@.ids.last();
		}
		proof! {
			assert(list@ == items(&self.segments));
			assert(self.listed_at(list.len() - 1));
		}
		proof_decl! {
			let tracked live = self.pen.borrow().live.tracked_borrow(id).copy();
		}
		// SAFETY: the writer's list holds the segment while `self` is borrowed.
		let header = unsafe {
			proof_with!(Tracked(&live.header));
			Segment::header(tail)
		};
		let at = (end - header.start) as usize;
		proof! {
			assert(*header == self.live(list.len() - 1).header);
			assert(self.pen@.unwritten.contains_key(at as nat));
		}
		proof_decl! {
			let tracked mut slot = self.pen.borrow_mut().unwritten.tracked_remove(at as nat);
		}
		// SAFETY: the writer's list holds the segment, and `reserve` left `end` inside it.
		let place = unsafe {
			proof_with!(Tracked(&live.header));
			Segment::slot(tail, at)
		};
		// SAFETY: a slot of a live segment, which no reader sees until `filled` covers it.
		unsafe {
			proof_with!(Tracked(&mut slot));
			write(place, value);
		}
		proof_decl! {
			let tracked slot = Frozen::new(slot);
		}
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof_decl! {
				let ghost before = ledger;
			}
			proof! {
				self.pen.borrow().view.agree(&ledger.view);
				live.find(&ledger, self.key(), tail.as_ptr());
			}
			// Release so a reader, or the free, that sees the count sees the slot.
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(ledger.filled.tracked_borrow_mut(id))))]
			header.filled.store(at + 1, Ordering::Release);
			proof! {
				ledger.slots.tracked_insert((id, at as nat), slot);
				let view = before.view@;
				let new_view = View {
					segments: view.segments.insert(id, SegmentView { filled: (at + 1) as usize, ..view.segments[id] }),
					..view
				};
				self.pen.borrow_mut().view.update(&mut ledger.view, new_view);
				assert(id + 1 == view.ids);
				wrote(view, id, (at + 1) as usize);
				kept(before.history@, view, new_view);
				assert forall|i: nat| #[trigger] new_view.segments.contains_key(i) implies segment_inv(ledger, i) by {
					assert(segment_inv(before, i));
					// Spelled out: Verus proves each conjunct of `segment_inv` but not the whole.
					let segment = new_view.segments[i];
					assert forall|a: nat| a < segment.filled implies {
						&&& #[trigger] ledger.slots.contains_key((i, a))
						&&& ledger.slots[(i, a)]@.ptr() == slot_ptr(segment.ptr, a as int)
						&&& ledger.slots[(i, a)]@.is_init()
					} by {
						if i != id || a < at {
							assert(before.slots.contains_key((i, a)));
						}
					}
				}
				assert(ledger.registry@.dom() =~= new_view.segments.dom());
			}
		});
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof_decl! {
				let ghost before = ledger;
			}
			proof! { self.pen.borrow().view.agree(&ledger.view); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut ledger.end)))]
			self.shared.end.store(end + 1, Ordering::Release);
			proof! {
				let view = before.view@;
				let new_view = View { end: (end + 1) as u64, steps: view.steps + 1, ..view };
				assert(id + 1 == view.ids);
				stored(view, new_view);
				self.pen.borrow_mut().view.update(&mut ledger.view, new_view);
				record(&mut ledger, view);
				unmoved(before, ledger);
			}
		});
		proof! {
			assert(self.pen@.ids == mid.pen@.ids);
			assert(self.view().segments[id].filled == at + 1);
			assert(self.view().end == end + 1);
			assert forall|i: int| 0 <= i < items(&self.segments).len() implies #[trigger] self.listed_at(i) by {
				assert(mid.listed_at(i));
			}
			let len = items(&self.segments).len();
			assert(self.pen@.ids[len - 1] == id);
			let tail = self.live(len - 1);
			assert(tail == SegmentView { filled: (at + 1) as usize, ..mid.live(len - 1) });
			assert(tail.header.start + tail.filled == self.view().end);
			assert forall|a: nat| tail.filled <= a < tail.header.capacity implies {
				&&& #[trigger] self.pen@.unwritten.contains_key(a)
				&&& self.pen@.unwritten[a].ptr() == slot_ptr(tail.ptr, a as int)
				&&& self.pen@.unwritten[a].is_uninit()
			} by {
				assert(mid.pen@.unwritten.contains_key(a));
			}
			assert(self.tail_ok());
		}
	}

	/// Evict every entry below `index`, retiring each segment wholly below it. An
	/// `index` past the end skips to it: the next entry gets `index`.
	///
	/// A retired segment is freed once no read that began before this is still running,
	/// whether or not its readers ever read again. The last segment goes only with every
	/// entry, and its unused slots with it: the next entry starts a segment of its own.
	// Its own solver: a proof this large fails or passes with unrelated queries beside it.
	#[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
	#[cfg_attr(verus_keep_ghost, verus_spec(
		requires
			old(self).wf(),
		ensures
			final(self).wf(),
			final(self).spec_base() == if index <= old(self).spec_base() && index < old(self).committed() {
				old(self).spec_base()
			} else {
				index
			},
			final(self).committed() == if index > old(self).committed() { index } else { old(self).committed() },
	))]
	pub fn evict(&mut self, index: u64) {
		// Evicting to the end goes on even when nothing is left to evict, so a reserved
		// segment no entry reached goes with it.
		let end = self.end();
		if index <= self.base() && index < end {
			return;
		}
		let skip = index > end;
		// Stored before the segments are retired: a reader that still sees the old base
		// pinned before their retirement, so they outlive its read.
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof_decl! {
				let ghost before = ledger;
			}
			proof! { self.pen.borrow().view.agree(&ledger.view); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut ledger.base)))]
			self.shared.base.store(index, Ordering::Release);
			proof! {
				let view = before.view@;
				let new_view = View { base: index, steps: view.steps + 1, ..view };
				stored(view, new_view);
				self.pen.borrow_mut().view.update(&mut ledger.view, new_view);
				record(&mut ledger, view);
				unmoved(before, ledger);
			}
		});
		if skip {
			open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
				proof_decl! {
					let ghost before = ledger;
				}
				proof! { self.pen.borrow().view.agree(&ledger.view); }
				#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut ledger.end)))]
				self.shared.end.store(index, Ordering::Release);
				proof! {
					let view = before.view@;
					let new_view = View { end: index, steps: view.steps + 1, ..view };
					stored(view, new_view);
					self.pen.borrow_mut().view.update(&mut ledger.view, new_view);
					record(&mut ledger, view);
					unmoved(before, ledger);
				}
			});
		}
		proof! {
			assert forall|i: int| 0 <= i < items(&self.segments).len() implies #[trigger] self.listed_at(i) by {
				assert(old(self).listed_at(i));
			}
			assert(self.view().segments == old(self).view().segments);
			assert(self.pen@.ids == old(self).pen@.ids);
			assert(self.pen@.unwritten == old(self).pen@.unwritten);
			let len = items(&self.segments).len();
			if !skip && len > 0 {
				assert(self.view().end == old(self).view().end);
				assert(self.live(len - 1) == old(self).live(len - 1));
			}
		}

		// The segments whose written entries all fall below `index`: a prefix, since
		// segments are in order.
		let list: &[NonNull<Segment<T>>] = &self.segments;
		proof! { assert(list@ == items(&self.segments)); }
		let mut evicted = 0;
		#[cfg_attr(verus_keep_ghost, verus_spec(
			invariant
				self.listed(),
				skip ==> index == self.committed(),
				!skip ==> self.tail_ok(),
				self.spec_base() == index,
				list@ == items(&self.segments),
				evicted <= list.len(),
				forall|i: int| 0 <= i < evicted ==> #[trigger] self.live(i).header.start + self.live(i).filled <= index,
			ensures
				skip ==> evicted == list.len(),
			decreases list.len() - evicted,
		))]
		while evicted < list.len() {
			proof! { assert(self.listed_at(evicted as int)); }
			proof_decl! {
				let ghost id = self.pen@.ids[evicted as int];
				let tracked live = self.pen.borrow().live.tracked_borrow(id);
			}
			// SAFETY: the writer's list holds the segment while `self` is borrowed.
			let segment = unsafe {
				proof_with!(Tracked(&live.header));
				Segment::header(list[evicted])
			};
			let filled;
			open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
				proof! {
					self.pen.borrow().view.agree(&ledger.view);
					live.find(&ledger, self.key(), list[evicted as int].as_ptr());
				}
				// Relaxed: only this writer stores it.
				#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(ledger.filled.tracked_borrow(id))))]
				let loaded = segment.filled.load(Ordering::Relaxed);
				filled = loaded;
				proof! {
					assert(filled == self.view().segments[id].filled);
					assert(*segment == self.live(evicted as int).header);
				}
			});
			if segment.start + filled as u64 > index {
				break;
			}
			evicted += 1;
		}
		if evicted == 0 {
			self.take_evicted(index);
			return;
		}
		let head = if evicted < list.len() {
			list[evicted].as_ptr()
		} else {
			ptr::null_mut()
		};
		proof_decl! {
			let ghost next = if evicted < list.len() { Some(self.pen@.ids[evicted as int]) } else { None };
		}
		proof! {
			if evicted < list.len() {
				assert(self.listed_at(evicted as int));
			}
		}
		proof_decl! {
			let ghost pre = *self;
		}
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof_decl! {
				let ghost before = ledger;
			}
			proof! { self.pen.borrow().view.agree(&ledger.view); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut ledger.head)))]
			self.shared.head.store(head, Ordering::Release);
			proof! {
				let view = before.view@;
				let new_view = View { head: next, steps: view.steps + 1, ..view };
				// The last segment retired: below the base, and the tail when it is the last listed.
				let last = (view.live() + evicted - 1) as nat;
				assert(self.pen@.ids[evicted - 1] == last);
				assert(self.live(evicted - 1) == view.segments[last]);
				self.pen.borrow_mut().view.update(&mut ledger.view, new_view);
				retired(view, new_view);
				record(&mut ledger, view);
				unmoved(before, ledger);
				if evicted < list.len() {
					assert(self.listed_at(evicted as int));
				}
			}
		});
		proof! {
			assert forall|i: int| 0 <= i < items(&self.segments).len() implies #[trigger] self.listed_at(i) by {
				assert(pre.listed_at(i));
			}
		}
		proof_decl! {
			let ghost mid = *self;
		}
		let retired = drain_front(&mut self.segments, evicted);
		proof! {
			let tracked pen = self.pen.borrow_mut();
			pen.ids = pen.ids.subrange(evicted as int, pen.ids.len() as int);
		}
		if self.segments.is_empty() {
			// Free a spilled list too, so an emptied log costs only its shared state.
			self.segments = SmallVec::new();
		}
		self.uncount(&retired);
		self.retire(retired);
		self.take_evicted(index);
		proof! {
			let len = items(&self.segments).len();
			assert forall|i: int| 0 <= i < len implies #[trigger] self.listed_at(i) by {
				assert(mid.listed_at(i + evicted));
				assert(items(&self.segments)[i] == items(&mid.segments)[i + evicted]);
				assert(self.pen@.ids[i] == mid.pen@.ids[i + evicted]);
			}
			assert forall|i: int| 0 <= i < len implies #[trigger] self.pen@.ids[i] == self.view().live() + i by {
				assert(self.pen@.ids[i] == mid.pen@.ids[i + evicted]);
			}
			assert(self.view().live() + self.pen@.ids.len() == self.view().ids);
			if len > 0 {
				assert(self.pen@.ids[len - 1] == mid.pen@.ids[mid.pen@.ids.len() - 1]);
				assert(items(&self.segments)[len - 1] == items(&mid.segments)[mid.pen@.ids.len() - 1]);
			}
		}
	}

	/// The first entry not evicted.
	#[cfg_attr(verus_keep_ghost, verus_spec(base =>
		requires
			self.wf(),
		ensures
			base == self.spec_base(),
	))]
	pub fn base(&self) -> u64 {
		let base;
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			proof! { self.pen.borrow().view.agree(&ledger.view); }
			// Relaxed: only this writer stores it.
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.base)))]
			let loaded = self.shared.base.load(Ordering::Relaxed);
			base = loaded;
		});
		base
	}

	/// Stop counting the heap of segments leaving the log.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	#[cfg_attr(verus_keep_ghost, verus_spec(
		ensures
			final(self).shared == old(self).shared,
			final(self).segments == old(self).segments,
			final(self).pen == old(self).pen,
	))]
	fn uncount(&mut self, segments: &[NonNull<Segment<T>>]) {
		for segment in segments {
			// SAFETY: still live; retired after this.
			self.heap -= Segment::<T>::heap(unsafe { segment.as_ref() }.capacity);
		}
	}

	/// Hand the entries evicted from the oldest live segment to the epoch collector,
	/// dropping them in place once no read pinned before the base moved can reach them,
	/// rather than when the whole segment retires: an entry can be large, and the segment
	/// holds up to 64. They stay in their slots until then, so a read still borrowing one
	/// sees it whole, interior mutability included.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn take_evicted(&self, index: u64) {
		let Some(&segment) = self.segments.first() else {
			return;
		};
		// SAFETY: the writer's segments are live.
		let header = unsafe { segment.as_ref() };
		let taken = header.taken.load(Ordering::Relaxed);
		let end = (index.saturating_sub(header.start) as usize).min(header.filled.unverified().load(Ordering::Relaxed));
		if end <= taken {
			return;
		}
		// The pending drop owns the segment too, so a retirement before it runs can't free
		// the slots under it. Relaxed: the writer still owns it.
		header.owners.fetch_add(1, Ordering::Relaxed);
		header.taken.store(end, Ordering::Release);
		let guard = self.shared.pin();
		let entries = Taken(segment, taken..end);
		// SAFETY: below the base, which is stored first, so only a read pinned before this
		// can still reach them, and the collector waits those out. The segment's free
		// skips them, and the ownership taken above keeps it allocated. `T: 'static`.
		unsafe {
			guard.defer_unchecked(move || {
				let Taken(segment, range) = entries;
				Segment::drop_entries(segment, range);
				Segment::release(segment);
			});
		}
		// Hand the garbage to the collector now rather than when this thread's bag fills.
		guard.flush();
	}

	/// Hand segments no reader can reach any more to the epoch collector.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn retire(&self, segments: SmallVec<[NonNull<Segment<T>>; 1]>) {
		let guard = self.shared.pin();
		for segment in segments {
			let segment = Retired(segment);
			// SAFETY: unlinked from the head and the base, so only a read pinned before
			// this can still reach it, and the collector waits those out. `T: 'static`, so
			// the entries outlive any delay.
			unsafe {
				guard.defer_unchecked(move || {
					let segment = segment;
					Segment::free(segment.0);
				});
			}
		}
		// Hand the garbage to the collector now rather than when this thread's bag fills.
		guard.flush();
	}
}

/// Reads a log's committed entries by index, without a lock.
///
/// Holds nothing between reads: [`Self::read`] pins the log for as long as its
/// [`Read`] lives.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct Reader<T> {
	shared: Arc<Shared<T>>,
	/// The segment of the last entry read, and its start. Only a hint: it may have been
	/// freed since, so a read trusts it only once the base shows it wasn't retired.
	hint: Option<(NonNull<Segment<T>>, u64)>,
	#[cfg(verus_keep_ghost_body)]
	reached: Tracked<Option<Reached<T>>>,
}

/// A [`Reader`] pinned for a run of reads, from [`Reader::read`].
///
/// No segment it can reach is freed while it lives, so hold it only for the reads and
/// drop it before parking.
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub struct Read<'a, T> {
	reader: &'a mut Reader<T>,
	_guard: ReadGuard,
	/// The step of the log's history the last read observed the log at.
	#[cfg(verus_keep_ghost_body)]
	seen: Tracked<Stamp>,
}

/// The pin behind a [`Read`], released only after the read's accesses.
///
/// A wrapper rather than a `Drop` on `Read` itself, which would hold the `Reader` borrow
/// until the end of the scope instead of the last use.
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct ReadGuard {
	_pin: epoch::Guard,
}

#[cfg(verus_keep_ghost)]
verus! {

impl<T> Reader<T> {
	/// The reader's hint, if any, names a segment the writer published.
	pub closed spec fn wf(&self) -> bool {
		&&& self.shared.wf()
		&&& match self.hint {
			None => true,
			Some((segment, start)) => self.reached@ matches Some(reached) && {
				&&& reached.wf(self.shared.key(), segment)
				&&& reached.header@.value().start == start
			},
		}
	}
}

/// A segment whose written slots hold the entry a read wants, and that entry's slot.
tracked struct Found<T> {
	reached: Reached<T>,
	slot: Frozen<PointsTo<T>>,
}

impl<T> Found<T> {
	spec fn wf(&self, key: Key, segment: NonNull<Segment<T>>, index: u64) -> bool {
		let header = self.reached.header@.value();
		&&& self.reached.wf(key, segment)
		&&& header.start <= index < header.start + header.capacity
		&&& self.slot@.ptr() == slot_ptr(segment.as_ptr(), index - header.start)
		&&& self.slot@.is_init()
	}
}

impl<T> Read<'_, T> {
	/// The pinned reader is well formed.
	pub closed spec fn wf(&self) -> bool {
		&&& self.reader.wf()
		&&& self.seen@.id() == self.history()
	}

	/// The step of the log's history at which the last [`Self::get`] observed the log,
	/// and the log then: for `Evicted` or `None`, a step its result held at.
	pub closed spec fn seen(&self) -> (nat, Snap) {
		self.seen@@
	}

	/// The stamp of [`Self::seen`], to pass as a later [`Self::get`]'s `since`.
	pub proof fn stamp(tracked &self) -> (tracked stamp: &Stamp)
		requires
			self.wf(),
		ensures
			stamp.id() == self.history(),
			stamp@ == self.seen(),
	{
		self.seen.borrow()
	}

	/// The log's history, which [`Stamp`]s witness steps of.
	pub closed spec fn history(&self) -> Loc {
		self.reader.shared.key().history
	}
}

/// What a walk that finds no segment for `index` needs to conclude `index` was evicted:
/// `index` was committed at step `from`, the walk starts at a segment live then, and
/// `index` is not below that segment's start unless it is below the base.
spec fn bound(from: Snap, index: u64, id: nat, start: u64) -> bool {
	&&& index < from.end
	&&& from.live <= id
	&&& (start <= index || index < from.base)
}

} // verus!

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> Reader<T> {
	/// Pin the log for a run of reads. Entries read through the returned handle stay
	/// alive until it drops; nothing does once it has.
	#[expect(clippy::collapsible_if, reason = "Verus does not parse let chains")]
	#[cfg_attr(verus_keep_ghost, verus_spec(read =>
		requires
			old(self).wf(),
		ensures
			read.wf(),
	))]
	pub fn read(&mut self) -> Read<'_, T> {
		let guard = self.shared.pin();
		let base;
		proof_decl! {
			let tracked mut seen = None;
		}
		open_atomic_invariant!(self.shared.ledger.borrow() => ledger => {
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.base)))]
			let loaded = self.shared.base.load(Ordering::Acquire);
			base = loaded;
			proof! { seen = Some(ledger.now.duplicate()); }
		});
		// A segment is retired only once the base passes its last entry, so one whose
		// start the base hasn't reached was not retired before this pin.
		if let Some((_, start)) = self.hint {
			if start < base {
				self.hint = None;
			}
		}
		proof_with!(seen: Tracked(seen.tracked_unwrap()));
		Read {
			reader: self,
			_guard: ReadGuard { _pin: guard },
		}
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> Read<'_, T> {
	/// The committed entry at `index`, or `None` when nothing is committed there yet.
	///
	/// Reads at increasing indices stay in the segment last read or follow its link to
	/// the next. Anything else, such as a reader's first read, starts from the log's
	/// oldest segment.
	///
	/// [`Evicted`] means `index` was below the base, and `None` that it was at or past the
	/// end, at some step of the log's history during the call: the proof records that
	/// step as `seen`, no earlier than `since`, any step the caller saw before
	/// calling, nor than the last call's.
	#[expect(clippy::collapsible_if, reason = "Verus does not parse let chains")]
	#[cfg_attr(verus_keep_ghost, verus_spec(entry =>
		with
			Tracked(since): Tracked<&Stamp>
		requires
			old(self).wf(),
			since.id() == old(self).history(),
		ensures
			final(self).wf(),
			final(self).history() == old(self).history(),
			since@.0 <= final(self).seen().0,
			old(self).seen().0 <= final(self).seen().0,
			match entry {
				Err(_) => index < final(self).seen().1.base,
				Ok(None) => final(self).seen().1.end <= index,
				Ok(Some(_)) => true,
			},
	))]
	pub fn get(&mut self, index: u64) -> Result<Option<&T>, Evicted> {
		let shared = &*self.reader.shared;
		proof_decl! {
			let ghost key = shared.key();
			let tracked mut last = since.duplicate();
		}
		let base;
		open_atomic_invariant!(shared.ledger.borrow() => ledger => {
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.base)))]
			let loaded = shared.base.load(Ordering::Acquire);
			base = loaded;
			proof! {
				last = stamp(&ledger, key, since);
				let tracked _ = stamp(&ledger, key, self.seen.borrow());
			}
		});
		// Every later step is no earlier than this one, so no earlier than `since` or the
		// last call's.
		proof_decl! {
			let tracked first = last.duplicate();
		}
		if index < base {
			proof! { self.seen = Tracked(last); }
			return Err(Evicted);
		}
		// The common read: the segment last read already holds `index`.
		if let Some((segment, start)) = self.reader.hint {
			if start <= index {
				proof_decl! {
					let tracked reached = self.reader.reached.borrow().tracked_borrow();
				}
				// SAFETY: this read's pin holds the hinted segment, per `Reader::read`'s check.
				let header = unsafe {
					proof_with!(Tracked(&reached.header));
					Segment::header(segment)
				};
				let filled;
				proof_decl! {
					let tracked mut slot = None;
				}
				open_atomic_invariant!(shared.ledger.borrow() => ledger => {
					proof! { reached.find(&ledger, key, segment.as_ptr()); }
					// Acquire pairs with the writer's Release of `filled`.
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(ledger.filled.tracked_borrow(reached.id))))]
					let loaded = header.filled.load(Ordering::Acquire);
					filled = loaded;
					proof! {
						assert(filled <= header.capacity);
						if index < start + filled {
							let at = (index - start) as nat;
							assert(ledger.slots.contains_key((reached.id, at)));
							slot = Some(ledger.slots.tracked_borrow((reached.id, at)).clone());
						}
						last = stamp(&ledger, key, &first);
					}
				});
				if index < start + filled as u64 {
					proof_decl! {
						let tracked slot = slot.tracked_unwrap();
					}
					// `filled` covers `index`, so its slot was written.
					// SAFETY: as above.
					let entry = unsafe {
						proof_with!(Tracked(&reached.header), Tracked(&slot));
						Segment::get(segment, index)
					};
					proof! { self.seen = Tracked(last); }
					return Ok(Some(entry));
				}
			}
		}
		// Acquire pairs with the writer's Release: every slot below `end` is written.
		let end;
		open_atomic_invariant!(shared.ledger.borrow() => ledger => {
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.end)))]
			let loaded = shared.end.load(Ordering::Acquire);
			end = loaded;
			proof! { last = stamp(&ledger, key, &first); }
		});
		if index >= end {
			proof! { self.seen = Tracked(last); }
			return Ok(None);
		}
		// The step at which `index` was committed.
		proof_decl! {
			let tracked seen = last.duplicate();
			let tracked mut found: Option<Found<T>> = None;
		}

		// The hint's chain can end short of `index` when the writer emptied the log and
		// started a fresh segment after this pin's check, so fall back to the head.
		let mut hinted = None;
		if let Some((segment, start)) = self.reader.hint {
			if start <= index {
				proof_decl! {
					let tracked reached = self.reader.reached.borrow().tracked_borrow();
				}
				proof_with!(Tracked(shared.ledger.borrow()), Tracked(reached), Tracked(&seen) => Tracked(walked));
				let stop = Self::walk(segment, index);
				hinted = stop;
				proof! {
					let tracked (f, out) = walked;
					found = f;
					last = out;
				}
			}
		}
		let segment = match hinted {
			Some(segment) => segment,
			None => {
				// Loaded under the pin: the writer moves the head before retiring what it
				// passes.
				let head;
				proof_decl! {
					let tracked mut oldest = None;
				}
				open_atomic_invariant!(shared.ledger.borrow() => ledger => {
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&ledger.head)))]
					let loaded = shared.head.load(Ordering::Acquire);
					head = loaded;
					proof! {
						last = stamp(&ledger, key, &seen);
						reveal(View::chain_ok);
						let view = ledger.view@;
						if let Some(id) = view.head {
							assert(segment_inv(ledger, id));
							oldest = Some(Reached::of(&ledger, key, id));
							// The head starts at or below the base.
							assert(view.segments[view.live()].header.start <= view.base);
						}
						assert(head@.addr == 0 ==> index < last@.1.base);
						assert(head@.addr != 0 ==> (oldest matches Some(f) && f.wf_at(key, head)
							&& bound(last@.1, index, f.id, f.header@.value().start)));
					}
				});
				let Some(head) = NonNull::new(head) else {
					// Evicted since the base was checked.
					proof! { self.seen = Tracked(last); }
					return Err(Evicted);
				};
				proof_decl! {
					let tracked oldest = oldest.tracked_unwrap();
					let tracked from = last.duplicate();
				}
				proof_with!(Tracked(shared.ledger.borrow()), Tracked(&oldest), Tracked(&from) => Tracked(walked));
				let stop = Self::walk(head, index);
				proof! {
					let tracked (f, out) = walked;
					found = f;
					last = out;
				}
				match stop {
					Some(segment) => segment,
					None => {
						// Evicted since the base was checked.
						proof! { self.seen = Tracked(last); }
						return Err(Evicted);
					}
				}
			}
		};
		proof_decl! {
			let tracked Found { reached, slot } = found.tracked_unwrap();
		}
		// SAFETY: found under this read's pin, which holds it.
		let header = unsafe {
			proof_with!(Tracked(&reached.header));
			Segment::header(segment)
		};
		// Only as good as this pin's, which `Reader::read` checks before trusting it.
		self.reader.hint = Some((segment, header.start));
		proof! {
			self.reader.reached = Tracked(Some(reached.copy()));
		}
		// `filled` covers `index`, so its slot was written.
		// SAFETY: as above.
		let entry = unsafe {
			proof_with!(Tracked(&reached.header), Tracked(&slot));
			Segment::get(segment, index)
		};
		proof! { self.seen = Tracked(last); }
		Ok(Some(entry))
	}

	/// Follow links from `segment` to the one whose written slots hold `index`, if any.
	///
	/// Finding none means `index` was evicted, if `index` was committed at step `from`,
	/// `segment` was live then, and `index` is not below its start unless below the base:
	/// a live segment whose range holds a committed index has written it, and a retired
	/// one that hasn't was the tail, retired with every entry.
	#[cfg_attr(verus_keep_ghost, verifier::exec_allows_no_decreases_clause)]
	#[cfg_attr(verus_keep_ghost, verus_spec(hit =>
		with
			Tracked(ledger): Tracked<&AtomicInvariant<Key, Ledger<T>, LedgerPred>>,
			Tracked(reached): Tracked<&Reached<T>>,
			Tracked(from): Tracked<&Stamp>
			-> walked: Tracked<(Option<Found<T>>, Stamp)>
		requires
			ledger.namespace() == LEDGER,
			reached.wf(ledger.constant(), segment),
			from.id() == ledger.constant().history,
		ensures
			hit matches Some(stop) ==> walked@.0 matches Some(f) && f.wf(ledger.constant(), stop, index),
			walked@.1.id() == ledger.constant().history,
			from@.0 <= walked@.1@.0,
			hit is None && bound(from@.1, index, reached.id, reached.header@.value().start)
				==> index < walked@.1@.1.base,
	))]
	fn walk(segment: NonNull<Segment<T>>, index: u64) -> Option<NonNull<Segment<T>>> {
		let mut segment = segment;
		let mut hit = None;
		proof_decl! {
			let ghost claim = bound(from@.1, index, reached.id, reached.header@.value().start);
			let tracked mut reached = reached.copy();
			let tracked mut found: Option<Found<T>> = None;
			let tracked mut last = from.duplicate();
		}
		#[cfg_attr(verus_keep_ghost, verus_spec(
			invariant
				ledger.namespace() == LEDGER,
				reached.wf(ledger.constant(), segment),
				from.id() == ledger.constant().history,
				last.id() == ledger.constant().history,
				from@.0 <= last@.0,
				from@.1.le(last@.1),
				claim ==> bound(from@.1, index, reached.id, reached.header@.value().start),
			invariant_except_break
				hit is None,
			ensures
				hit matches Some(stop) ==> found matches Some(f) && f.wf(ledger.constant(), stop, index),
				hit is None && claim ==> index < last@.1.base,
		))]
		loop {
			// SAFETY: linked from a segment the caller reached under its pin, which holds it.
			let header = unsafe {
				proof_with!(Tracked(&reached.header));
				Segment::header(segment)
			};
			// Only where the walk began: it moves on only past a segment's range, which is
			// where the next one starts.
			if index < header.start {
				break;
			}
			if index < header.start + header.capacity as u64 {
				let filled;
				proof_decl! {
					let tracked mut slot = None;
				}
				open_atomic_invariant!(ledger => inner => {
					proof! { reached.find(&inner, ledger.constant(), segment.as_ptr()); }
					// Acquire pairs with the writer's Release of `filled`.
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(inner.filled.tracked_borrow(reached.id))))]
					let loaded = header.filled.load(Ordering::Acquire);
					filled = loaded;
					proof! {
						assert(filled <= header.capacity);
						if index < header.start + filled {
							let at = (index - header.start) as nat;
							assert(inner.slots.contains_key((reached.id, at)));
							slot = Some(inner.slots.tracked_borrow((reached.id, at)).clone());
						}
						last = stamp(&inner, ledger.constant(), from);
						let view = inner.view@;
						let id = reached.id;
						if claim && index >= header.start + filled {
							reveal(View::chain_ok);
							reveal(recorded);
							// A linked segment is full, so `index` would be written: this is
							// the tail, or was retired as it.
							assert(view.linked(id));
							assert(view.segments[id].next is None);
							assert(inner.history@[from@.0] == from@.1);
							if id >= view.live() && id + 1 < view.ids {
								assert(view.segments[id].next is Some);
							}
						}
					}
				});
				if index < header.start + filled as u64 {
					proof! {
						found = Some(Found { reached: reached.copy(), slot: slot.tracked_unwrap() });
					}
					hit = Some(segment);
				}
				break;
			}
			// A segment links its successor before anything is written into it, so a
			// segment without a link is the tail, or was retired as it.
			let next;
			proof_decl! {
				let tracked mut successor = None;
			}
			open_atomic_invariant!(ledger => inner => {
				proof! { reached.find(&inner, ledger.constant(), segment.as_ptr()); }
				#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(inner.next.tracked_borrow(reached.id))))]
				let loaded = header.next.load(Ordering::Acquire);
				next = loaded;
				proof! {
					last = stamp(&inner, ledger.constant(), from);
					let view = inner.view@;
					let id = reached.id;
					reveal(View::chain_ok);
					reveal(recorded);
					assert(view.linked(id));
					if let Some(n) = view.segments[id].next {
						assert(segment_inv(inner, n));
						successor = Some(Reached::of(&inner, ledger.constant(), n));
					} else if claim {
						assert(inner.history@[from@.0] == from@.1);
						if id >= view.live() && id + 1 < view.ids {
							assert(view.segments[id].next is Some);
						}
					}
				}
			});
			match NonNull::new(next) {
				Some(next) => segment = next,
				None => break,
			}
			proof! {
				reached = successor.tracked_unwrap();
			}
		}
		proof_with!(|= Tracked((found, last)));
		hit
	}
}

impl<T> Segment<T> {
	/// Heap a segment of `capacity` slots occupies: its header and slots.
	const fn heap(capacity: usize) -> usize {
		(offset_of!(Self, slots) + capacity * size_of::<Slot<T>>()).next_multiple_of(align_of::<Self>())
	}

	fn layout(capacity: usize) -> Layout {
		Layout::from_size_align(Self::heap(capacity), align_of::<Self>()).expect("a segment fits in memory")
	}

	/// The written entry at `index`, for the writer, which is outside the proof.
	///
	/// # Safety
	///
	/// `segment` stays live for `'a`, and the write that filled `index` happened before
	/// this.
	unsafe fn get_unverified<'a>(segment: NonNull<Self>, index: u64) -> &'a T {
		// SAFETY: per the caller, the slot is in bounds, written, and never written again.
		unsafe {
			let at = (index - segment.as_ref().start) as usize;
			&*Self::slot(segment, at)
		}
	}

	/// Drop the written entries in `range`, in place.
	///
	/// # Safety
	///
	/// `segment` is live, every slot in `range` is written, no reader can reach them any
	/// more, and this is their only drop.
	unsafe fn drop_entries(segment: NonNull<Self>, range: std::ops::Range<usize>) {
		for at in range {
			// SAFETY: written and unreachable, per the caller.
			unsafe { Self::slot(segment, at).drop_in_place() };
		}
	}

	/// Drop the entries eviction didn't already hand over, and give up the writer's
	/// ownership.
	///
	/// # Safety
	///
	/// No reader can reach `segment` any more, and this is its only retirement.
	unsafe fn free(segment: NonNull<Self>) {
		// SAFETY: live until the release below, and the writer stored both counts before
		// retiring it.
		unsafe {
			let header = segment.as_ref();
			let (taken, filled) = (
				header.taken.load(Ordering::Acquire),
				header.filled.unverified().load(Ordering::Acquire),
			);
			Self::drop_entries(segment, taken..filled);
			Self::release(segment);
		}
	}

	/// Give up one ownership, freeing the segment if it was the last. Its entries were
	/// all dropped already.
	///
	/// # Safety
	///
	/// The caller owns `segment` and touches it no more.
	unsafe fn release(segment: NonNull<Self>) {
		// SAFETY: live while the caller owns it.
		let header = unsafe { segment.as_ref() };
		// Release so the last owner's free comes after every other owner's drops.
		if header.owners.fetch_sub(1, Ordering::Release) != 1 {
			return;
		}
		// An Acquire load, as std's `Arc` does, rather than `fence(Acquire)`: the same ordering,
		// but ThreadSanitizer models it and not fences.
		header.owners.load(Ordering::Acquire);
		// The header holds only atomics and the slots `MaybeUninit`s whose entries are
		// already dropped, so nothing needs dropping before the free.
		let capacity = header.capacity;
		// SAFETY: the last owner, so nothing else uses the segment.
		unsafe { alloc::dealloc(segment.as_ptr().cast(), Self::layout(capacity)) };
	}
}

// A panic can't leave a slot half-written: `push` writes it whole, then publishes it.
impl<T: RefUnwindSafe> RefUnwindSafe for Segment<T> {}
impl<T: RefUnwindSafe> UnwindSafe for Segment<T> {}

/// A retired segment on its way to the epoch collector.
struct Retired<T>(NonNull<Segment<T>>);

/// Entries evicted from a live segment, on their way to the epoch collector, which
/// drops them in place and then gives up their hold on the segment.
struct Taken<T>(NonNull<Segment<T>>, std::ops::Range<usize>);

// SAFETY: whichever thread runs the collector drops the entries, which `T: Send` allows.
unsafe impl<T: Send> Send for Taken<T> {}

// SAFETY: whichever thread frees the segment drops its entries, which `T: Send` allows.
unsafe impl<T: Send> Send for Retired<T> {}

// SAFETY: the writer owns its segments, which hold `T`s that readers on other threads
// borrow and that the collector may drop on another thread.
unsafe impl<T: Send + Sync + 'static> Send for Writer<T> {}
// SAFETY: `&Writer` only reads committed entries, which only `&mut Writer` retires.
unsafe impl<T: Send + Sync + 'static> Sync for Writer<T> {}

impl<T: Send + Sync + 'static> Writer<T> {
	/// Bytes the shared state occupies.
	const SHARED: usize = shared_heap::<T>();

	/// Bytes a log occupies once its first entry is appended: the shared state and the
	/// first segment.
	pub const HEAP: usize = Self::SHARED + Segment::<T>::heap(FIRST_SEGMENT);

	/// Bytes the largest segment occupies: the most one eviction frees at once.
	pub const SEGMENT_HEAP: usize = Segment::<T>::heap(MAX_SEGMENT);

	/// Conservative amortized heap per entry in a full segment, including the
	/// segment header and room for doubling the writer's segment index.
	pub const ENTRY_HEAP: usize = (Self::SEGMENT_HEAP + 2 * size_of::<NonNull<Segment<T>>>()).div_ceil(MAX_SEGMENT);

	/// Bytes this log occupies: its shared state and the segments it holds, which grow in
	/// steps as entries arrive.
	pub fn heap(&self) -> usize {
		let list = match self.segments.spilled() {
			true => self.segments.capacity() * size_of::<NonNull<Segment<T>>>(),
			false => 0,
		};
		self.heap + list
	}

	/// Each index whose eviction frees heap, in increasing order, with [`Self::heap`] once
	/// [`Self::evict`] runs to it from here: the end of each segment, which retires whole.
	pub fn evictions(&self) -> impl Iterator<Item = Eviction> + '_ {
		let list = self.heap() - self.heap;
		let end = |at: usize| {
			// SAFETY: the writer's segments are live while `&self` is borrowed.
			let segment = unsafe { self.segments[at].as_ref() };
			segment.start + segment.filled.unverified().load(Ordering::Relaxed) as u64
		};
		let mut heap = self.heap;
		(0..self.segments.len()).filter_map(move |at| {
			// SAFETY: as above.
			heap -= Segment::<T>::heap(unsafe { self.segments[at].as_ref() }.capacity);
			match at + 1 == self.segments.len() {
				// An emptied log frees its spilled list too.
				true => Some(Eviction {
					index: end(at),
					heap_after: heap,
				}),
				// A segment ending where the next one does (an empty reservation) retires with it.
				false if end(at + 1) == end(at) => None,
				false => Some(Eviction {
					index: end(at),
					heap_after: heap + list,
				}),
			}
		})
	}

	/// The committed entry at `index`, unless it was evicted.
	pub fn get(&self, index: u64) -> Option<&T> {
		if index < self.base() || index >= self.end() {
			return None;
		}
		let at = self.segments.partition_point(|segment| {
			// SAFETY: the writer's segments are live while `&self` is borrowed.
			let segment = unsafe { segment.as_ref() };
			segment.start + segment.filled.unverified().load(Ordering::Relaxed) as u64 <= index
		});
		let segment = *self.segments.get(at)?;
		// SAFETY: live while `&self` is, since only `&mut self` retires it, and this
		// writer wrote `index`: it is below the end, at or past the base.
		(unsafe { segment.as_ref() }.start <= index).then(|| unsafe { Segment::get_unverified(segment, index) })
	}
}

impl<T: Send + Sync + 'static> Drop for Writer<T> {
	/// Evict every entry, so readers that outlive the writer hold nothing.
	fn drop(&mut self) {
		// Through the verified eviction, so the head moves with the proof's ledger.
		self.evict(self.end());
	}
}

impl<T: Send + Sync + 'static> Default for Writer<T> {
	fn default() -> Self {
		Self::new(0)
	}
}

impl<T: Send + Sync + 'static> fmt::Debug for Writer<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Writer")
			.field("base", &self.base())
			.field("end", &self.end())
			.finish_non_exhaustive()
	}
}

// SAFETY: the hint is dereferenced only under a pin that keeps its segment alive, and
// readers only share `&T`.
unsafe impl<T: Send + Sync> Send for Reader<T> {}
// SAFETY: as above; reads take `&mut self`.
unsafe impl<T: Send + Sync> Sync for Reader<T> {}

impl<T> Clone for Reader<T> {
	fn clone(&self) -> Self {
		Self {
			shared: self.shared.clone(),
			hint: self.hint,
			// TRUSTED: outside the proof; a clone holds the same segment, so the same ghost
			// state.
			#[cfg(verus_keep_ghost_body)]
			reached: Tracked::assume_new(),
		}
	}
}

impl<T> fmt::Debug for Reader<T> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Reader")
			.field("segment", &self.hint.map(|(_, start)| start))
			.finish_non_exhaustive()
	}
}

impl Drop for ReadGuard {
	/// Order the read's accesses before whatever the thread pins next, then unpin.
	///
	/// The collector frees a segment once it sees every thread unpinned or pinned anew,
	/// and the free must happen after the reads it waited out. Seeing the unpin, a
	/// Release store, orders them. Seeing a later pin may not: off x86, crossbeam-epoch
	/// 0.9 pins with a Relaxed store, which carries nothing of the pin before it. This
	/// fence makes every later store to the thread's epoch carry these reads to the
	/// collector's Acquire fence. On x86 it compiles to nothing.
	fn drop(&mut self) {
		fence(Ordering::Release);
	}
}

#[cfg(test)]
mod trace;

#[cfg(test)]
mod test {
	use std::sync::{Arc as StdArc, Mutex};

	use super::*;

	/// Reclamation assertions use their own domain, so unrelated log reads cannot pin it.
	fn isolated<T: Send + Sync + 'static>(start: u64) -> (Writer<T>, epoch::Collector) {
		let collector = epoch::Collector::new();
		let mut writer = Writer::new(start);
		Arc::get_mut(&mut writer.shared).unwrap().collector = Some(collector.clone());
		(writer, collector)
	}

	/// The `[start, end)` of each live segment, oldest first.
	fn layout<T: Send + Sync + 'static>(writer: &Writer<T>) -> Vec<(u64, u64)> {
		writer
			.segments
			.iter()
			// SAFETY: the writer's segments are live while `writer` is borrowed.
			.map(|segment| unsafe { segment.as_ref() })
			.map(|segment| (segment.start, segment.start + segment.capacity as u64))
			.collect()
	}

	/// Advance the local domain beyond the retirement epoch and drain its garbage.
	fn collect(collector: &epoch::Collector) {
		let handle = collector.register();
		for _ in 0..8 {
			handle.pin().flush();
		}
	}

	fn get<T: Clone>(reader: &mut Reader<T>, index: u64) -> Result<Option<T>, Evicted> {
		Ok(reader.read().get(index)?.cloned())
	}

	/// Every committed entry reads back at its index, across segment boundaries, from a
	/// reader that started before any of them existed or one that jumps.
	#[test]
	fn reads_every_entry_across_segments() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		assert_eq!(get(&mut reader, 0), Ok(None));
		for i in 0..300u64 {
			writer.push(i);
		}
		let mut read = reader.read();
		for i in 0..300u64 {
			assert_eq!(read.get(i), Ok(Some(&i)));
			assert_eq!(writer.get(i), Some(&i));
		}
		assert_eq!(read.get(300), Ok(None));
		assert_eq!(writer.get(300), None);
		// A fresh reader jumping far walks the links from the oldest segment, and one
		// reading backwards starts over from there.
		let mut fresh = writer.reader();
		assert_eq!(get(&mut fresh, 299), Ok(Some(299)));
		assert_eq!(get(&mut fresh, 5), Ok(Some(5)));
	}

	/// Segments double from one slot to the largest, and `heap` counts each one once it
	/// is allocated.
	#[test]
	fn segments_double_up_to_the_largest() {
		let mut writer = Writer::<u64>::new(0);
		assert_eq!(writer.heap(), Writer::<u64>::SHARED);
		writer.reserve();
		assert_eq!(writer.heap(), Writer::<u64>::HEAP);
		// Reserving again with the slot still free allocates nothing.
		writer.reserve();
		assert_eq!(writer.heap(), Writer::<u64>::HEAP);

		for i in 0..200u64 {
			writer.push(i);
		}
		assert_eq!(
			layout(&writer),
			[
				(0, 1),
				(1, 3),
				(3, 7),
				(7, 15),
				(15, 31),
				(31, 63),
				(63, 127),
				(127, 191),
				(191, 255)
			]
		);
		let slots: usize = [1, 2, 4, 8, 16, 32, 64, 64, 64]
			.into_iter()
			.map(Segment::<u64>::heap)
			.sum();
		let list = writer.segments.capacity() * size_of::<NonNull<Segment<u64>>>();
		assert!(writer.segments.spilled());
		assert_eq!(writer.heap(), Writer::<u64>::SHARED + slots + list);
	}

	/// A segment's heap is its allocation's real size.
	#[test]
	fn heap_matches_layout() {
		let header = Layout::new::<Segment<StdArc<()>>>();
		let slots = Layout::array::<Slot<StdArc<()>>>(4).unwrap();
		let layout = header.extend(slots).unwrap().0.pad_to_align();
		assert_eq!(Segment::<StdArc<()>>::layout(4), layout);
	}

	/// A log can start past zero; nothing below its start is readable.
	#[test]
	fn starts_past_zero() {
		let mut writer = Writer::new(10);
		let mut reader = writer.reader();
		writer.push("a");
		assert_eq!(get(&mut reader, 9), Err(Evicted));
		assert_eq!(get(&mut reader, 10), Ok(Some("a")));
		assert_eq!(writer.end(), 11);
	}

	/// Evicting retires whole segments below the base, and a reader below it sees
	/// [`Evicted`] rather than a stale entry, even in the segment it last read.
	#[test]
	fn eviction_retires_whole_segments() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		for i in 0..10u64 {
			writer.push(i);
		}
		assert_eq!(layout(&writer), [(0, 1), (1, 3), (3, 7), (7, 15)]);
		assert_eq!(get(&mut reader, 1), Ok(Some(1)));

		writer.evict(2);
		assert_eq!(writer.base(), 2);
		assert_eq!(layout(&writer), [(1, 3), (3, 7), (7, 15)], "entry 2 keeps its segment");
		assert_eq!(get(&mut reader, 1), Err(Evicted));
		assert_eq!(writer.get(1), None);
		assert_eq!(get(&mut reader, 2), Ok(Some(2)));

		writer.evict(3);
		assert_eq!(layout(&writer), [(3, 7), (7, 15)]);
		let list = writer.segments.capacity() * size_of::<NonNull<Segment<u64>>>();
		let heap = Writer::<u64>::SHARED + Segment::<u64>::heap(4) + Segment::<u64>::heap(8) + list;
		assert_eq!(writer.heap(), heap);
		// The reader's segment went; it starts over from the head.
		assert_eq!(get(&mut reader, 3), Ok(Some(3)));
		assert_eq!(get(&mut reader, 9), Ok(Some(9)));
	}

	/// Evicting frees the entries even while a reader that read them never reads again,
	/// and that reader finds them evicted if it does.
	#[test]
	fn eviction_frees_whatever_readers_do() {
		let entry = StdArc::new(());
		let (mut writer, collector) = isolated(0);
		let mut reader = writer.reader();
		for _ in 0..3 {
			writer.push(entry.clone());
		}
		assert!(get(&mut reader, 1).unwrap().is_some());
		writer.evict(3);
		collect(&collector);
		assert_eq!(StdArc::strong_count(&entry), 1, "freed while the reader idles");
		assert_eq!(get(&mut reader, 1), Err(Evicted));
		assert_eq!(get(&mut reader, 3), Ok(None));
	}

	/// A read in progress keeps what it can reach until it ends.
	#[test]
	fn a_read_outlasts_eviction() {
		let entry = StdArc::new(());
		let (mut writer, collector) = isolated(0);
		let mut reader = writer.reader();
		writer.push(entry.clone());
		let mut read = reader.read();
		let held = read.get(0).unwrap().unwrap();
		writer.evict(1);
		collect(&collector);
		assert_eq!(StdArc::strong_count(held), 2, "pinned by the read");
		drop(read);
		collect(&collector);
		assert_eq!(StdArc::strong_count(&entry), 1);
	}

	/// A read that spans the writer emptying the log and appending again finds the new
	/// entry, though the segment it last read was cut off from the new one.
	#[test]
	fn a_read_spans_a_full_eviction() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		writer.push(0u64);
		let mut read = reader.read();
		assert_eq!(read.get(0), Ok(Some(&0)));
		writer.evict(1);
		writer.push(1);
		assert_eq!(read.get(0), Err(Evicted));
		assert_eq!(read.get(1), Ok(Some(&1)));
	}

	/// Evicting everything drops the last segment with its unused slots, and the next
	/// entry starts a fresh segment that a reader whose hint was the old one does not
	/// misread.
	#[test]
	fn evicting_the_tail_starts_a_new_segment() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		for i in 0..2u64 {
			writer.push(i);
		}
		// The second segment holds entry 1 with room for entry 2.
		assert_eq!(layout(&writer), [(0, 1), (1, 3)]);
		assert_eq!(get(&mut reader, 1), Ok(Some(1)));

		writer.evict(2);
		assert_eq!(writer.heap(), Writer::<u64>::SHARED, "the list goes too");
		assert!(writer.segments.is_empty());

		writer.push(2);
		writer.push(3);
		assert_eq!(layout(&writer), [(2, 3), (3, 5)]);
		let mut fresh = writer.reader();
		for reader in [&mut reader, &mut fresh] {
			assert_eq!(get(reader, 1), Err(Evicted));
			assert_eq!(get(reader, 2), Ok(Some(2)));
			assert_eq!(get(reader, 3), Ok(Some(3)));
		}
	}

	/// Evicting part of a segment drops those entries once no read can reach them, not
	/// when the whole segment retires, and never drops one twice.
	#[test]
	fn evicting_inside_a_segment_drops_its_entries() {
		let (mut writer, collector) = isolated(0);
		let entries: Vec<_> = (0..6).map(Arc::new).collect();
		for entry in &entries {
			writer.push(entry.clone());
		}
		// Segments of 1, 2, and 4 slots: the last holds entries 3 to 5 of its 4.
		writer.evict(4);
		writer.evict(5);
		collect(&collector);
		for (index, entry) in entries.iter().enumerate() {
			let held = usize::from(index >= 5);
			assert_eq!(Arc::strong_count(entry), 1 + held, "entry {index}");
		}
		drop(writer);
		collect(&collector);
		assert!(entries.iter().all(|entry| Arc::strong_count(entry) == 1));
	}

	/// A read that still holds an evicted entry may mutate it through interior
	/// mutability, and the entry dropped later is the one it mutated, not a stale copy.
	#[test]
	fn an_evicted_entry_a_read_still_holds_drops_as_mutated() {
		let (mut writer, collector) = isolated(0);
		let held = StdArc::new(());
		for _ in 0..3 {
			writer.push(Mutex::new(vec![held.clone()]));
		}
		let mut reader = writer.reader();
		let mut read = reader.read();
		// Segments of 1 and 2 slots: entry 1 shares the second with entry 2.
		let entry = read.get(1).unwrap().unwrap();
		writer.evict(2);
		let taken = std::mem::take(&mut *entry.lock().unwrap());
		drop(read);
		drop(taken);
		collect(&collector);
		assert_eq!(StdArc::strong_count(&held), 2, "only entry 2 still holds it");
		drop(writer);
		collect(&collector);
		assert_eq!(StdArc::strong_count(&held), 1);
	}

	/// Evicting past the end skips those indices: the next entry lands at the new base.
	#[test]
	fn evicting_past_the_end_skips() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		writer.reserve();
		writer.evict(100);
		assert_eq!((writer.base(), writer.end()), (100, 100));
		assert_eq!(
			writer.heap(),
			Writer::<&str>::SHARED,
			"the reserved segment went with the skip"
		);
		writer.push("x");
		assert_eq!(get(&mut reader, 99), Err(Evicted));
		assert_eq!(get(&mut reader, 100), Ok(Some("x")));
	}

	/// Every index below `u64::MAX` takes an entry.
	#[test]
	fn the_last_index_is_usable() {
		let mut writer = Writer::new(u64::MAX - 2);
		let mut reader = writer.reader();
		writer.push("a");
		writer.push("b");
		assert_eq!(writer.end(), u64::MAX);
		assert_eq!(get(&mut reader, u64::MAX - 1), Ok(Some("b")));
	}

	/// No index is left once the end reaches `u64::MAX`.
	#[test]
	#[should_panic(expected = "log index overflow")]
	fn pushing_past_the_last_index_panics() {
		let mut writer = Writer::new(u64::MAX);
		writer.push("a");
	}

	/// Evicting to the end, as dropping the writer does, frees a segment reserved but
	/// never written.
	#[test]
	fn evicting_to_the_end_frees_a_reservation() {
		let mut writer = Writer::<&str>::new(0);
		writer.reserve();
		writer.evict(0);
		assert_eq!(
			writer.heap(),
			Writer::<&str>::SHARED,
			"the reservation went with the eviction"
		);
	}

	/// A clone reads independently from where the original's segment was.
	#[test]
	fn clones_read_independently() {
		let mut writer = Writer::new(0);
		let mut reader = writer.reader();
		for i in 0..20u64 {
			writer.push(i);
		}
		assert_eq!(get(&mut reader, 10), Ok(Some(10)));
		let mut clone = reader.clone();
		assert_eq!(get(&mut clone, 11), Ok(Some(11)));
		assert_eq!(get(&mut reader, 19), Ok(Some(19)));
		assert_eq!(get(&mut clone, 12), Ok(Some(12)));
	}

	/// A reader that outlives the writer sees every entry evicted, and nothing stays
	/// alive for it.
	#[test]
	fn reader_outlives_writer() {
		let _unrelated = epoch::pin();
		let entry = StdArc::new(());
		let (mut writer, collector) = isolated(0);
		let mut reader = writer.reader();
		for _ in 0..20 {
			writer.push(entry.clone());
		}
		assert!(get(&mut reader, 10).unwrap().is_some());
		drop(writer);
		collect(&collector);
		assert_eq!(StdArc::strong_count(&entry), 1);
		assert_eq!(get(&mut reader, 10), Err(Evicted));
		assert_eq!(get(&mut reader, 20), Ok(None));
	}
}

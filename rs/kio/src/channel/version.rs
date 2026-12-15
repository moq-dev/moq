//! The value lock serializes writers. A publication changes the version even
//! at wraparound, and no publication can clear closure.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) const CLOSED: u64 = 1;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(next =>
	ensures
		next != old,
		(next & CLOSED != 0) == (close || old & CLOSED != 0),
))]
pub(super) fn publish(old: u64, close: bool) -> u64 {
	let bumped = old.wrapping_add(2);
	#[cfg(verus_keep_ghost)]
	proof! {
		assert((bumped == (old + 2u64) as u64 ||
			(old == u64::MAX && bumped == 1) ||
			(old == u64::MAX - 1 && bumped == 0)) ==>
			bumped != old && (bumped & 1) == (old & 1) &&
			((bumped | 1) & 1) == 1 && (bumped | 1) != old) by (bit_vector);
	}
	if close { bumped | CLOSED } else { bumped }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(skip =>
	ensures
		skip == (judged == Some(current) && current & CLOSED == 0),
))]
pub(super) fn unchanged(current: u64, judged: Option<u64>) -> bool {
	match judged {
		Some(seen) => current == seen && current & CLOSED == 0,
		None => false,
	}
}

/// Recheck under the waiter lock, after joining the list.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(wake =>
	ensures wake == (current != seen),
))]
pub(super) fn raced(current: u64, seen: u64) -> bool {
	current != seen
}

// The waiter lock orders registration against the drain. The recheck
// can still see the old value when the drain is *after* registration.
// Compose the actual writer, recheck and watch predicates for either order.
#[cfg(verus_keep_ghost)]
#[verus_verify]
#[verus_spec(
	requires seen & CLOSED == 0,
)]
fn registration(seen: u64, close: bool, drained_first: bool, published_first: bool) {
	let next = publish(seen, close);
	let current = if drained_first || published_first { next } else { seen };
	let self_wake = raced(current, seen);
	let skip = unchanged(next, Some(seen));
	let fresh = unchanged(next, None);
	let closed_again = publish(next, true);
	let reopen = unchanged(closed_again, Some(closed_again));
	proof! {
		assert(self_wake || !drained_first);
		assert(!skip && !fresh && !reopen);
	}
}

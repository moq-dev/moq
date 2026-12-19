#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Leave the requested headroom, subject to the configured capacity.
/// Saturating the sample first can only underestimate free space.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        capacity.is_some() ==> result <= capacity.unwrap(),
        result > 0 ==> result + headroom <= used + available,
        available <= headroom ==> result <= used,
        result == spec_target(used, available, headroom, capacity),
))]
pub fn target(used: u64, available: u64, headroom: u64, capacity: Option<u64>) -> u64 {
	let budget = used.saturating_add(available).saturating_sub(headroom);
	match capacity {
		Some(cap) => budget.min(cap),
		None => budget,
	}
}

#[cfg(verus_keep_ghost)]
verus! {

pub open spec fn spec_target(used: u64, available: u64, headroom: u64, capacity: Option<u64>) -> int {
	let sample = if used + available > u64::MAX { u64::MAX as int } else { used + available };
	let spare = if sample > headroom { sample - headroom } else { 0int };
	match capacity {
		Some(cap) if cap < spare => cap as int,
		_ => spare,
	}
}

/// A larger reserve or less available memory cannot raise the resize target.
proof fn pressure_monotone(used: u64, low: u64, high: u64, small: u64, large: u64, capacity: Option<u64>)
	requires low <= high, small <= large,
	ensures spec_target(used, low, large, capacity) <= spec_target(used, high, small, capacity),
{}

}

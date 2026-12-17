//! A burst's balance is tokens minus debt. Prove conservation at each end
//! of the bucket on the same code the pacer runs, with just rs verify.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Spending past the burst incurs debt, at most the greater of a burst and this datagram.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        tokens <= capacity,
        tokens == 0 || debt == 0,
        debt <= u64::MAX - u16::MAX,
    ensures
        r.0 <= capacity,
        r.1 <= capacity || r.1 <= bytes,
        r.0 == 0 || r.1 == 0,
        r.0 - r.1 == if tokens - debt - bytes < -(capacity as int) && tokens - debt - bytes < -(bytes as int) {
            if capacity > bytes { -(capacity as int) } else { -(bytes as int) }
        } else { tokens - debt - bytes },
))]
pub(crate) fn spend(capacity: u64, tokens: u64, debt: u64, bytes: u16) -> (u64, u64) {
    let bytes = bytes as u64;
    let spent = bytes.min(tokens);
    (
        tokens - spent,
        (debt + bytes - spent).min(capacity.max(bytes)),
    )
}

/// Earnings settle debt before replenishing the burst. The cap also bounds a saturated sum.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        tokens <= capacity,
        tokens == 0 || debt == 0,
    ensures
        r.0 <= capacity,
        r.1 <= debt,
        r.0 == 0 || r.1 == 0,
        r.0 - r.1 == if tokens - debt + earned > capacity { capacity as int } else { tokens - debt + earned },
))]
pub(crate) fn refill(capacity: u64, tokens: u64, debt: u64, earned: u64) -> (u64, u64) {
    let repaid = earned.min(debt);
    (
        tokens.saturating_add(earned - repaid).min(capacity),
        debt - repaid,
    )
}

//! Arithmetic at the boundary between individual owners and shared atomic counters.
#[cfg(verus_keep_ghost)]
use super::*;

/// Replace one owner's contribution with one atomic addition. Subtraction and
/// addition on both kinds of atomic have the same two's complement bit pattern.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures r as int == encode(new - old),
))]
fn delta(old: u64, new: u64) -> u64 {
	new.wrapping_sub(old)
}

/// Encode a signed counter update in the atomic's two's-complement width.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures r as int == encode(if add { n as int } else { -(n as int) }),
))]
pub(in crate::model) fn counter_delta(n: u64, add: bool) -> u64 {
	if add { n } else { 0u64.wrapping_sub(n) }
}

/// A contribution to both moments of the evictable population.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures
		r.0 as int == encode(stamp(new) - stamp(old)),
		r.1 as int == encode(present(new) - present(old)),
))]
pub(super) fn sample(old: Option<u64>, new: Option<u64>) -> (u64, u64) {
	(
		delta(old.unwrap_or(0), new.unwrap_or(0)),
		delta(old.is_some() as u64, new.is_some() as u64),
	)
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures
		count == 0 ==> r == None::<u64>,
		count > 0 ==> r == Some((sum / count) as u64),
))]
pub(super) fn mean(sum: u64, count: u64) -> Option<u64> {
	sum.checked_div(count)
}

/// What the pool can reclaim, or the debt left after a payment.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures r == if bytes > spared { bytes - spared } else { 0int }, r <= bytes,
))]
pub(in crate::model) fn remaining(bytes: u64, spared: u64) -> u64 {
	bytes.saturating_sub(spared)
}

/// Grow the carried debt only up to the sampled reclaimable bytes.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
	ensures
		r <= limit,
		r as int == vstd::math::min(limit as int, owed + (if stale { 2int } else { 1int }) * accrued),
))]
pub(in crate::model) fn carry(owed: u64, accrued: u64, stale: bool, limit: u64) -> u64 {
	let added = if stale { accrued.saturating_mul(2) } else { accrued };
	owed.saturating_add(added).min(limit)
}

#[cfg(verus_keep_ghost)]
verus! {
	pub open spec fn encode(x: int) -> int { if x < 0 { x + 0x1_0000_0000_0000_0000int } else { x } }

	// Induction step for used and recorded. Split out the changing owner from
	// the sum of all other owners. Setting new to zero releases its last byte.
	proof fn replace(rest: nat, old: nat, new: nat, total: u64, change: u64)
		requires
			total == rest + old,
			rest + new <= u64::MAX,
			change == encode(new - old),
		ensures
			old <= total,
			(total + change) % 0x1_0000_0000_0000_0000int == rest + new,
	{
		if new < old {
			assert(total + change == rest + new + 0x1_0000_0000_0000_0000int);
		}
	}

	// One instance per signed counter, including one per bounded session.
	// A footprint RMW changes the owner before its counter update. Pending
	// deltas can be applied in any order, even leaving a negative balance.
	// Each footprint change first queues a signed difference, then a
	// fetch_add/sub publishes it. Preserve the sum modulo the atomic width
	// at both steps, including across intermediate signed wraparound.
	spec fn reconciles(balance: i64, pending: int, owners: int) -> bool {
		(balance + pending - owners) % 0x1_0000_0000_0000_0000int == 0
	}

	proof fn change_owner(balance: i64, pending: int, rest: nat, old: nat, new: nat)
		requires reconciles(balance, pending, (rest + old) as int),
		ensures reconciles(balance, pending + (new - old), (rest + new) as int),
	{}

	proof fn publish(before: i64, after: i64, pending: int, change: int, owners: nat)
		requires
			reconciles(before, pending, owners as int),
			(after - before - change) % 0x1_0000_0000_0000_0000int == 0,
		ensures
			reconciles(after, pending - change, owners as int),
			pending == change && owners <= i64::MAX ==> after == owners,
	{
		assert(after + (pending - change) - owners ==
			(before + pending - owners) + (after - before - change));
		vstd::arithmetic::div_mod::lemma_add_mod_noop(
			before + pending - owners, after - before - change, 0x1_0000_0000_0000_0000int);
	}

	pub open spec fn stamp(s: Option<u64>) -> int { match s { Some(t) => t as int, None => 0 } }
	pub open spec fn present(s: Option<u64>) -> int { if s.is_some() { 1 } else { 0 } }

	// Twenty years, rounding each year up to 366 days, plus both boost bits.
	spec fn horizon() -> int { (20 * 366 * 86400000int / TICK_MS as int) * 4 + 3 }

	// The remaining population excludes the changed group. With no old
	// sample this is insertion, with no new one removal, otherwise refresh.
	proof fn moments(rest: nat, count: nat, lo: nat, hi: nat, old: Option<u64>, new: Option<u64>,
		sum: u64, len: u64, ds: u64, dn: u64)
		requires
			lo <= hi <= horizon(),
			count + present(new) <= 70_000_000,
			lo * count <= rest <= hi * count,
			new.is_some() ==> lo <= stamp(new) <= hi,
			sum == rest + stamp(old), len == count + present(old),
			ds == encode(stamp(new) - stamp(old)), dn == encode(present(new) - present(old)),
		ensures
			rest + stamp(new) <= u64::MAX,
			(sum + ds) % 0x1_0000_0000_0000_0000int == rest + stamp(new),
			(len + dn) % 0x1_0000_0000_0000_0000int == count + present(new),
			count + present(new) > 0 ==> lo <= (rest + stamp(new)) / (count + present(new)) <= hi,
	{
		let n = count + present(new);
		let s = rest + stamp(new);
		assert(lo * n <= s <= hi * n) by {
			if new.is_some() {
				assert(lo * (count + 1) == lo * count + lo) by (nonlinear_arith);
				assert(hi * (count + 1) == hi * count + hi) by (nonlinear_arith);
			}
		}
		assert(hi * n <= u64::MAX) by (nonlinear_arith)
			requires hi <= 25_297_920_003, 0 <= n <= 70_000_000;
		replace(rest, stamp(old) as nat, stamp(new) as nat, sum, ds);
		replace(count, present(old) as nat, present(new) as nat, len, dn);
		if n > 0 {
			vstd::arithmetic::div_mod::lemma_div_is_ordered(lo * n, s, n);
			vstd::arithmetic::div_mod::lemma_div_is_ordered(s, hi * n, n);
			vstd::arithmetic::div_mod::lemma_div_by_multiple(lo as int, n);
			vstd::arithmetic::div_mod::lemma_div_by_multiple(hi as int, n);
		}
	}
}

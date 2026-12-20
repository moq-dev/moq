use super::*;

#[kani::proof]
fn probe_precedes_stale() {
	let share: u64 = kani::any();
	kani::assume(share <= Jitter::MAX);
	let interval: u64 = kani::any();
	let probe = Jitter(share).probe_nanos(interval);
	assert!(probe <= interval && interval - probe <= interval / 8);
	assert!(u128::from(probe) * 2 <= u128::from(interval) * u128::from(STALE_INTERVALS));
}

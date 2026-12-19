use super::*;

// Generate Duration in its native representation. This covers the entire
// nanosecond clock range without bit-blasting division by a billion.
fn sample() -> Duration {
	let secs: u64 = kani::any();
	let nanos: u32 = kani::any();
	kani::assume(secs <= u64::MAX / 1_000_000_000 && nanos < 1_000_000_000);
	Duration::new(secs, nanos)
}

#[kani::proof]
fn rtt_and_pto() {
	let first = sample();
	let second = sample();
	let delay = sample();
	let mut rtt = RttEstimator::new(first);
	rtt.update(Duration::ZERO, first);
	rtt.update(delay, second);
	assert_eq!(rtt.min(), first.min(second));
	assert!(rtt.min() <= rtt.get() && rtt.get() <= first.max(second));
	assert!(rtt.pto_base() > rtt.get());
}

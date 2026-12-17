use super::*;

fn count() -> u64 {
	let n: u64 = kani::any();
	kani::assume(n <= crate::VarInt::MAX.into_inner());
	n
}

fn feedback() -> frame::EcnCounts {
	frame::EcnCounts {
		ect0: count(),
		ect1: count(),
		ce: count(),
	}
}

// An invalid report must not move the baseline. Valid counters are QUIC
// varints, so even the sum of three deltas fits in the accumulator.
#[kani::proof]
fn ecn_is_transactional() {
	let mut space = NumberSpace::new(Instant::ZERO);
	let old = feedback();
	let new = feedback();
	let acked = count();
	space.ecn_feedback = old;
	let result = space.detect_ecn(acked, new);
	let valid = new.ect0 >= old.ect0
		&& new.ect1 == old.ect1
		&& new.ce >= old.ce
		&& new.ect0 + new.ce >= old.ect0 + old.ce + acked;
	assert_eq!(result.is_ok(), valid);
	let expected = if valid { new } else { old };
	assert_eq!(space.ecn_feedback.ect0, expected.ect0);
	assert_eq!(space.ecn_feedback.ect1, expected.ect1);
	assert_eq!(space.ecn_feedback.ce, expected.ce);
	if let Ok(ce) = result {
		assert_eq!(ce, new.ce > old.ce);
	}
}

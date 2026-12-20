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

#[kani::proof]
fn crypto_extent_is_a_varint() {
	let offset: u64 = kani::any();
	let len: u64 = kani::any();
	let end = crypto_end(offset, len);
	let sum = u128::from(offset) + u128::from(len);
	assert_eq!(end.is_ok(), sum <= u128::from(VarInt::MAX.into_inner()));
	if let Ok(end) = end {
		assert_eq!(u128::from(end), sum);
	}
}

#[kani::proof]
#[kani::unwind(4)]
fn crypto_offsets_survive_retransmission() {
	let mut space = PacketSpace::new();
	assert_eq!(space.crypto_offset, 0);
	// Use both offset widths at the boundaries. A fixed room for each
	// makes the split concrete without restricting the extent proof.
	let base = if kani::any() { 0 } else { VarInt::MAX.into_inner() - 16 };
	space.crypto_offset = base;
	space.append_crypto(Bytes::from_static(b"0123456789abcdef")).unwrap();
	assert_eq!(space.crypto_offset, base + 16);
	let room = frame::Crypto::SIZE_BOUND + 1;
	let first = space.take_crypto(room).unwrap();
	assert_eq!(first.offset, base);
	let split = first.data.len();
	assert!(split > 0 && split < 16);
	let mut wire = [0; frame::Crypto::SIZE_BOUND + 1];
	first.encode(&mut wire.as_mut_slice());
	queue_crypto(&mut space.pending.crypto, [first]);
	let resent = space.take_crypto(room).unwrap();
	assert_eq!(resent.offset, base);
	assert_eq!(resent.data.len(), split);
	let tail = space.take_crypto(32).unwrap();
	assert_eq!(tail.offset, base + split as u64);
	assert_eq!(tail.data.len(), 16 - split);
	assert!(space.pending.crypto.is_empty());
	if base != 0 {
		assert!(space.append_crypto(Bytes::from_static(b"x")).is_err());
		assert!(space.pending.crypto.is_empty());
	}
}

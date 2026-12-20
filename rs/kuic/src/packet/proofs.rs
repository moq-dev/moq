use super::*;

#[kani::proof]
#[kani::unwind(4)]
fn arbitrary_header_decode_is_bounded() {
	let bytes: [u8; 16] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut cursor = io::Cursor::new(&bytes[..len]);
	let cid = FixedLengthConnectionIdParser::new(kani::any_where(|&n| n <= 8));
	let _ = ProtectedHeader::decode(&mut cursor, &cid, kani::any());
	assert!(cursor.position() <= len as u64);
}

#[kani::proof]
#[kani::unwind(8)]
fn packet_number_lengths_are_bounded() {
	let bytes: [u8; 4] = kani::any();
	let len = PacketNumber::decode_len(kani::any());
	let mut input = &bytes[..len];
	let pn = PacketNumber::decode(len, &mut input).unwrap();
	assert_eq!(pn.len(), len);
	assert!(input.is_empty());
}

const LIMIT: u64 = 1 << 62;

#[kani::proof]
fn packet_number_roundtrip() {
	let n: u64 = kani::any_where(|&n| n < LIMIT);
	let ack: u64 = kani::any_where(|&ack| ack < LIMIT);
	let encoded = PacketNumber::new(n, ack);
	assert_eq!(encoded.is_some(), n >= ack && n - ack < 1 << 31);
	if let Some(pn) = encoded {
		let half = 1u64 << (8 * pn.len() - 1);
		assert!(n - ack < half);
		assert!(pn.len() == 1 || n - ack >= half >> 8);
		let expected: u64 = kani::any();
		kani::assume(expected <= LIMIT && n.abs_diff(expected) < half);
		assert_eq!(pn.expand(expected), n);
	}
}

#[kani::proof]
fn packet_number_expands_to_nearest_legal_value() {
	let expected: u64 = kani::any();
	let low: u32 = kani::any();
	let pn = match kani::any::<u8>() % 4 {
		0 => PacketNumber::U8(low as u8),
		1 => PacketNumber::U16(low as u16),
		2 => PacketNumber::U24(low & 0xff_ffff),
		_ => PacketNumber::U32(low),
	};
	let win = 1u64 << (8 * pn.len());
	let n = pn.expand(expected);
	assert!(n < LIMIT);
	assert_eq!(n % win, u64::from(low) % win);
	// The higher packet number wins ties between neighboring windows.
	assert!(n < win || n.abs_diff(expected) <= (n - win).abs_diff(expected));
	assert!(n + win >= LIMIT || n.abs_diff(expected) < (n + win).abs_diff(expected));
}

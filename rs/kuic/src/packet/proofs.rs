use super::*;

#[kani::proof]
#[kani::unwind(4)]
fn arbitrary_header_decode_is_bounded() {
	let bytes: [u8; 2] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut cursor = io::Cursor::new(&bytes[..len]);
	let before = cursor.position();
	let _ = ProtectedHeader::decode(&mut cursor, &FixedLengthConnectionIdParser::new(0), false);
	assert!(cursor.position() >= before);
	assert!(cursor.position() <= len as u64);
}

#[kani::proof]
fn empty_datagram_decode_is_safe() {
	let _ = PartialDecode::new(BytesMut::new(), &FixedLengthConnectionIdParser::new(0), false);
}

#[kani::proof]
#[kani::unwind(8)]
fn packet_number_lengths_are_bounded() {
	let bytes: [u8; 4] = kani::any();
	let len = match kani::any::<u8>() % 3 {
		0 => 1,
		1 => 2,
		_ => 4,
	};
	let mut input = &bytes[..len];
	let _ = PacketNumber::decode(len, &mut input);
	assert!(input.len() <= len);
}

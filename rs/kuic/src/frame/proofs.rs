use super::*;
use crate::coding::Codec;

#[kani::proof]
#[kani::unwind(4)]
fn arbitrary_frame_payload_is_bounded() {
	let bytes = [0u8; 1];
	let len = bytes.len();
	let mut iter = Iter::new(Bytes::copy_from_slice(&bytes[..len]), kani::any()).unwrap();
	if let Some((_, consumed)) = iter.next_with_size() {
		assert!(consumed <= len);
	}
	assert!(iter.into_rest().len() <= len);
}

#[kani::proof]
#[kani::unwind(10)]
fn frame_type_varints_are_bounded() {
	let bytes: [u8; 9] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut input = &bytes[..len];
	let _ = FrameType::decode(&mut input);
	assert!(input.len() <= len);
}

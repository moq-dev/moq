use super::*;

#[kani::proof]
#[kani::unwind(10)]
fn every_valid_value_round_trips() {
	let value: u64 = kani::any_where(|&value| value <= VarInt::MAX.into_inner());
	let value = VarInt::from_u64(value).unwrap();
	let mut encoded = Vec::new();
	value.encode(&mut encoded);
	assert_eq!(encoded.len(), value.size());
	let mut input = encoded.as_slice();
	assert_eq!(VarInt::decode(&mut input).unwrap(), value);
	assert!(input.is_empty());
}

#[kani::proof]
#[kani::unwind(10)]
fn every_input_is_bounded() {
	let bytes: [u8; VarInt::MAX_SIZE] = kani::any();
	let len: usize = kani::any_where(|&len| len <= VarInt::MAX_SIZE);
	let mut input = &bytes[..len];
	let before = input.len();
	let _ = VarInt::decode(&mut input);
	assert!(input.len() <= before);
}

#[kani::proof]
fn unchecked_constructors_have_their_precondition() {
	let value: u64 = kani::any_where(|&value| value <= VarInt::MAX.into_inner());
	let value = unsafe { VarInt::from_u64_unchecked(value) };
	assert!(value.into_inner() <= VarInt::MAX.into_inner());
}

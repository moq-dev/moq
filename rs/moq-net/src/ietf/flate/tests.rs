use super::*;

#[test]
fn negotiation_requires_an_offer() {
	for version in crate::Versions::default()
		.iter()
		.filter_map(|v| Version::try_from(*v).ok())
	{
		let mut parameters = Parameters::default();
		assert!(!from_setup(&parameters).unwrap());
		into_setup(&mut parameters);
		assert!(from_setup(&parameters).unwrap());
		use crate::coding::{Decode, Encode};
		let encoded = parameters.encode_bytes(version).unwrap();
		let (decoded, consumed) = Parameters::decode_slice(&encoded, version).unwrap();
		assert_eq!(consumed, encoded.len());
		assert!(from_setup(&decoded).unwrap());
		for invalid in [0, 2, u64::MAX >> 2] {
			parameters.set_varint(ParameterVarInt::Flate, invalid);
			assert!(from_setup(&parameters).is_err());
		}
	}
}

#[test]
fn setup_code_point_is_even_and_not_grease() {
	assert_eq!(OPTION % 2, 0);
	assert_ne!((OPTION - 0x9d) % 0x7f, 0);
	const { assert!(OPTION >= 0x4000) };
}

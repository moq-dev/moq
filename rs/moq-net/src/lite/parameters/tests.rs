use super::*;

#[test]
fn large_bags_preserve_order_and_reject_duplicates() {
	let version = Version::Lite07;
	let mut params = Parameters::default();
	for kind in 100..1124 {
		params.set_bytes(kind, Vec::new());
	}
	let encoded = params.encode_bytes(version).unwrap();
	let mut reader = Decoder::new(&encoded, version.into());
	assert_eq!(Parameters::decode(&mut reader, version).unwrap().0, params.0);

	let mut duplicate = Vec::new();
	let mut writer = Encoder::new(&mut duplicate, version.into());
	writer.varint(1025).unwrap();
	for kind in (100..1124).chain([100]) {
		writer.varint(kind).unwrap();
		writer.bytes(&[]).unwrap();
	}
	assert!(matches!(
		Parameters::decode(&mut Decoder::new(&duplicate, version.into()), version),
		Err(DecodeError::Duplicate)
	));
}

#[test]
fn a_declared_count_does_not_allocate_before_its_entries_arrive() {
	let version = Version::Lite07;
	let mut data = Vec::new();
	Encoder::new(&mut data, version.into()).varint(u64::MAX).unwrap();
	assert!(matches!(
		Parameters::decode(&mut Decoder::new(&data, version.into()), version),
		Err(DecodeError::Short)
	));
}

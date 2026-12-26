use super::*;

/// Every accepted type converts back to the value it was read from.
#[test]
fn types_round_trip() {
	let control: Vec<u64> = (0..=u8::MAX.into())
		.filter_map(|wire| ControlType::try_from(wire).ok())
		.map(u64::from)
		.collect();
	assert_eq!(control, (0..=9).collect::<Vec<_>>());

	let data: Vec<u64> = (0..=u8::MAX.into())
		.filter_map(|wire| DataType::try_from(wire).ok())
		.map(u64::from)
		.collect();
	assert_eq!(data, [0, 1, 3]);
}

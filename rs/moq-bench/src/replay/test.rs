use super::*;

#[test]
fn replayed_groups_cannot_refresh_status() {
	let mut reader = Reader::default();
	let mut newest = None;
	assert_eq!(reader.arrive(&mut newest, 4, 90, 100), None);
	for sequence in [4, 3] {
		assert_eq!(reader.arrive(&mut newest, sequence, 110, 120), None);
		assert_eq!(
			(reader.groups, reader.last, reader.last_produced),
			(1, Some(100), Some(90))
		);
	}
	// A newer cached group advances the sequence but carries its original production time.
	assert_eq!(reader.arrive(&mut newest, 6, 95, 130), Some((100, Some(1))));
	assert_eq!(reader.last_produced, Some(95));
	// A new identity starts its own sequence, preserving the cross-identity gap.
	assert_eq!(reader.arrive(&mut None, 0, 140, 150), Some((130, None)));
	assert_eq!(
		(reader.groups, reader.last, reader.last_produced),
		(3, Some(150), Some(140))
	);
}

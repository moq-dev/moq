use super::*;

/// A bound keeps its coarseness on AV1's scale, unset ones keep the AV1 defaults, and a
/// ceiling pulls the default floor down. None is 0, which AV1 codes losslessly.
#[test]
fn qp_bounds_map_onto_av1_indices() {
	for (qp, expected) in [
		(Qp::default(), (32, 255)),
		(Qp::default().with_min(24), (74, 255)),
		(Qp::default().with_max(34), (32, 150)),
		(Qp::default().with_max(10), (9, 9)),
		(Qp::default().with_min(0).with_max(51), (1, 255)),
	] {
		assert_eq!(qindices(qp), expected, "{qp:?}");
	}
	assert!((0..=Qp::LIMIT).map(Qp::av1_index).is_sorted() && Qp::av1_index(0) > 0);
}

/// Each side rounds down to the driver's multiple, never to an odd size, and a picture smaller
/// than one block keeps its size for the open to refuse.
#[test]
fn sizes_round_down_to_the_drivers_alignment() {
	for (size, alignment, expected) in [
		((1920, 1080), (64, 16), (1920, 1072)),
		((1356, 762), (8, 2), (1352, 762)),
		((1366, 768), (1, 1), (1366, 768)),
		((32, 32), (64, 16), (32, 32)),
	] {
		let size = Size::new(size.0, size.1);
		assert_eq!(align(size, alignment), Size::new(expected.0, expected.1), "{size}");
	}
}

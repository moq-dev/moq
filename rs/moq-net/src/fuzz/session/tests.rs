use super::*;

/// A run is decided by its input alone, so a transcript recorded twice is the same bytes,
/// and a failing input replays exactly.
#[test]
fn recording_replays() {
	let record = || seeds().into_iter().map(|seed| seed.data).collect::<Vec<_>>();
	assert_eq!(record(), record());
}

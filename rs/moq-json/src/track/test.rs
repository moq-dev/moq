use super::*;
use moq_net::track::Range;
use std::time::Duration;

const LIVE: Start = Start::Live {
	min: None,
	max: Some(Duration::from_secs(5)),
};

/// A later join asks for no history below the group it is for, which was already read, and drops
/// only the ranges that end before it.
#[test]
fn a_later_join_asks_for_nothing_already_read() {
	let resumed = |ranges: &[Range]| {
		resume(&Subscription::default().with_ranges(ranges.iter().copied()), 7).map(|asked| asked.ranges)
	};
	let from = |start| Range::from(start).with_priority(3);
	assert_eq!(resumed(&[from(Start::Oldest)]), Some(vec![from(Start::Time(7))]));
	assert_eq!(resumed(&[from(Start::Time(0))]), Some(vec![from(Start::Time(7))]));
	assert_eq!(resumed(&[from(Start::Time(7))]), Some(vec![from(Start::Time(7))]));
	assert_eq!(resumed(&[from(Start::Time(9))]), Some(vec![from(Start::Time(9))]));
	assert_eq!(resumed(&[from(LIVE)]), Some(vec![from(LIVE)]));
	// An end includes its group.
	assert_eq!(
		resumed(&[
			from(Start::Oldest).with_end(6),
			from(Start::Oldest).with_end(7),
			from(LIVE)
		]),
		Some(vec![from(Start::Time(7)).with_end(7), from(LIVE)])
	);
	assert_eq!(resumed(&[from(Start::Oldest).with_end(6)]), None);
}

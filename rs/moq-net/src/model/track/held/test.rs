use super::*;

/// The first group to land in an awaited run is held, a later one in the fill's order is
/// not, and an earlier one takes the hold over.
#[test]
fn the_first_group_to_land_is_held() {
	let mut holds = Holds::default();
	assert!(holds.set(1, None, Some((10..20, Order::Ascending))).is_empty());
	assert_eq!(holds.land(15), vec![(15, true)]);
	assert!(holds.land(17).is_empty(), "later in the fill's order");
	assert_eq!(holds.land(12), vec![(12, true), (15, false)]);
	assert!(holds.land(30).is_empty(), "awaited by no fill");
	assert_eq!(holds.held_by(1), 1);

	// Accepted, it stays held; a fill awaiting nothing holds no landed group.
	assert!(holds.set(1, Some(12), None).is_empty());
	assert_eq!(holds.release(1), vec![(12, false)]);
	assert_eq!(holds.len(), 0);
}

/// Fills awaiting overlapping runs each hold a group landing in both, and one moving its
/// run leaves the other awaiting the rest of its own.
#[test]
fn overlapping_fills_each_await_their_own_run() {
	let mut holds = Holds::default();
	assert!(holds.set(1, None, Some((10..20, Order::Ascending))).is_empty());
	assert!(holds.set(2, None, Some((15..25, Order::Ascending))).is_empty());
	assert_eq!(holds.land(16), vec![(16, true)]);
	assert_eq!(holds.holders(16), &[1, 2]);

	// Fill 1 moves on: fill 2 still holds what lands in its run.
	assert_eq!(holds.release(1), Vec::new());
	assert_eq!(holds.holders(16), &[2]);
	assert_eq!(holds.land(15), vec![(15, true), (16, false)]);
	assert!(holds.land(12).is_empty(), "awaited by no fill any more");
	assert_eq!(holds.release(2), vec![(15, false)]);
	assert_eq!(holds.len(), 0);
}

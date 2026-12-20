use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering as AtomicOrdering},
};
use std::task::Wake;

use super::*;

/// A live subscription's group rank, on the one subscription these tests share.
/// Group order within a subscription is what most of them exercise, so scoping
/// them together is what keeps them testing it.
fn live(track: i8, group: u64) -> Priority {
	Priority::new(track, 0, group)
}

struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
	fn wake(self: Arc<Self>) {
		self.0.fetch_add(1, AtomicOrdering::Relaxed);
	}
}

/// Park every handle on a waiter of its own, the way `kio::Tasks` gives each
/// group serve its own slot waker. A shared waiter would dedup the wakes and hide
/// exactly what these assert.
struct Parked {
	handles: Vec<PriorityHandle>,
	wakes: Vec<Arc<WakeCount>>,
	waiters: Vec<kio::Waiter>,
}

impl Parked {
	fn new(handles: Vec<PriorityHandle>) -> Self {
		let wakes: Vec<_> = handles
			.iter()
			.map(|_| Arc::new(WakeCount(AtomicUsize::new(0))))
			.collect();
		let waiters = wakes
			.iter()
			.map(|wake| kio::Waiter::new(std::task::Waker::from(wake.clone())))
			.collect();

		let mut parked = Self {
			handles,
			wakes,
			waiters,
		};
		parked.park();
		parked
	}

	fn park(&mut self) {
		for (handle, waiter) in self.handles.iter_mut().zip(&self.waiters) {
			handle.current();
			assert!(handle.poll_next(waiter).is_pending());
		}
	}

	fn counts(&self) -> Vec<usize> {
		self.wakes.iter().map(|w| w.0.load(AtomicOrdering::Relaxed)).collect()
	}
}

/// Every group sits below an unidentified stream, and so below a control stream, and above
/// a parked one, with more urgent subscriptions and then newer groups kept longer.
#[test]
fn recv_group_stays_below_unidentified_streams() {
	for order in [Order::Descending, Order::Ascending] {
		assert!(recv_group(0, u64::MAX, order) < recv_group(1, 0, order));
		assert!(recv_group(0, 0, order) < recv_group(1, u64::MAX, order));
		assert!(recv_group(i8::MIN, u64::MAX, order) < recv_group(-1, 0, order));
		assert!(recv_group(i8::MAX, 0, order) < RECV_UNIDENTIFIED);
		assert!(recv_group(i8::MAX, u64::MAX, order) < RECV_UNIDENTIFIED);
		assert!(recv_group(i8::MIN, 0, order) > RECV_PARKED);
		assert!(recv_group(i8::MIN, u64::MAX, order) > RECV_PARKED);
	}
	// The group the subscription would deliver last is the first to go.
	assert!(recv_group(0, 0, Order::Descending) < recv_group(0, 1, Order::Descending));
	assert!(recv_group(0, 1, Order::Ascending) < recv_group(0, 0, Order::Ascending));
}

/// A group whose rank didn't move must not be re-polled. Every queued group parks on
/// its own waker, so a queue-wide notification would drag every stream machine in the
/// session through a pass that finds nothing changed.
#[test]
fn a_reorder_wakes_only_the_ranks_that_moved() {
	let queue = PriorityQueue::default();
	let parked = Parked::new((0..64).map(|group| queue.insert(live(-28, group))).collect());

	// Lowest priority yet, so it lands at the tail and shifts nobody.
	let tail = queue.insert(live(-78, 0));
	assert_eq!(parked.counts(), vec![0; 64], "a tail insert moved no other rank");

	// Highest priority yet, so every existing entry shifts down one.
	let front = queue.insert(live(i8::MAX, u64::MAX));
	assert_eq!(parked.counts(), vec![1; 64], "a front insert moved every other rank");

	drop((tail, front));
}

/// Overflow entries all report `u8::MAX`, so removing one changes nobody's rank.
#[test]
fn an_overflow_removal_wakes_nobody() {
	let queue = PriorityQueue::default();
	let fillers = (0..MAX_VEC_SIZE as u64).map(|group| queue.insert(live(72, group)));
	let overflow = (0..2).map(|group| queue.insert(live(-28, group)));
	let mut parked = Parked::new(fillers.chain(overflow).collect());

	let doomed = parked.handles.pop().expect("overflow handle");
	assert_eq!(doomed.seen, u8::MAX, "the dropped entry was in overflow");
	drop(doomed);

	let survivors = &parked.counts()[..parked.handles.len()];
	assert!(
		survivors.iter().all(|&count| count == 0),
		"an overflow removal woke {survivors:?}"
	);
}

/// The transport sends HIGHER values first, so the most urgent rank (0) must map
/// to the highest send order and overflow (u8::MAX) to the lowest. Emitting the
/// raw rank would transmit the stalest stream first.
#[test]
fn test_send_order_inverts_rank() {
	let queue = PriorityQueue::default();
	let mut top = queue.insert(live(72, 0));
	let mut low = queue.insert(live(-28, 0));

	assert_eq!(top.current(), 0);
	assert_eq!(top.send_order(), 255, "most urgent rank gets the highest send order");
	assert_eq!(low.current(), 1);
	assert_eq!(low.send_order(), 254);
}

#[test]
fn test_track_priority_ordering() {
	let queue = PriorityQueue::default();

	// Insert items with different track priorities
	let mut low = queue.insert(live(-78, 0));
	let mut high = queue.insert(live(127, 0));
	let mut mid = queue.insert(live(-28, 0));

	// With sorted vec, indices map exactly to priority order
	assert_eq!(high.current(), 0); // Highest priority
	assert_eq!(mid.current(), 1); // Middle priority
	assert_eq!(low.current(), 2); // Lowest priority
}

#[test]
fn test_group_priority_on_same_track() {
	let queue = PriorityQueue::default();

	// Same track priority, different groups
	let mut group10 = queue.insert(live(-28, 10));
	let mut group5 = queue.insert(live(-28, 5));
	let mut group1 = queue.insert(live(-28, 1));

	// Exact index mapping for sorted vec
	assert_eq!(group10.current(), 0);
	assert_eq!(group5.current(), 1);
	assert_eq!(group1.current(), 2);
}

/// `Ord` has to hold for every value: the queue sorts a shared vec, and a
/// comparator that says `a < b` and `b < a` is free to panic `sort`.
#[test]
fn test_ord_is_total() {
	let mixed = [
		Priority::new(-28, 7, 1),
		Priority::new(-28, 7, 2),
		Priority::new(-28, 7, 1).with_order(Order::Ascending),
		Priority::new(-28, 7, 2).with_order(Order::Ascending),
		Priority::new(-28, 8, 1),
		Priority::new(-28, 8, 1).with_publisher(5),
		Priority::new(72, 7, 1),
	];

	for a in mixed {
		for b in mixed {
			// Antisymmetric, and agreeing with Eq on what equality means.
			assert_eq!(a.cmp(&b), b.cmp(&a).reverse(), "{a:?} vs {b:?}");
			assert_eq!(a.cmp(&b) == Ordering::Equal, a == b, "{a:?} vs {b:?}");
			for c in mixed {
				if a.cmp(&b) != Ordering::Greater && b.cmp(&c) != Ordering::Greater {
					assert_ne!(a.cmp(&c), Ordering::Greater, "{a:?} <= {b:?} <= {c:?}");
				}
			}
		}
	}
}

#[test]
fn test_ascending_ranks_oldest_first() {
	let queue = PriorityQueue::default();
	let ascending = |group| Priority::new(-28, 0, group).with_order(Order::Ascending);
	let mut group5 = queue.insert(ascending(5));
	let mut group1 = queue.insert(ascending(1));
	let mut group10 = queue.insert(ascending(10));

	assert_eq!(group1.current(), 0);
	assert_eq!(group5.current(), 1);
	assert_eq!(group10.current(), 2);

	// Steering the subscription back to descending flips it once every group moved.
	for group in [&mut group1, &mut group5, &mut group10] {
		group.steer(-28, Order::Descending);
	}
	assert_eq!(group10.current(), 0);
	assert_eq!(group5.current(), 1);
	assert_eq!(group1.current(), 2);
}

/// Two streams of one group rank by the object each starts at, earliest first in either
/// order, and only after the group itself.
#[test]
fn test_earlier_start_ranks_first_within_a_group() {
	for order in [Order::Descending, Order::Ascending] {
		let queue = PriorityQueue::default();
		let stream = |group, start| Priority::new(-28, 0, group).with_order(order).with_start(start);
		// Queued first, so the slab id alone would rank it ahead.
		let mut rest = queue.insert(stream(5, 3));
		let mut head = queue.insert(stream(5, 0));
		let mut other = queue.insert(stream(4, 0));

		let expected = match order {
			Order::Descending => (0, 1, 2),
			Order::Ascending => (1, 2, 0),
		};
		assert_eq!(
			(head.current(), rest.current(), other.current()),
			expected,
			"{order:?}: the start of a group goes first, after the group order"
		);
	}
}

/// The publisher's priority breaks a tie between subscriptions at one track priority, and
/// only a tie: the subscriber's priority still wins outright.
#[test]
fn test_publisher_priority_breaks_ties() {
	let queue = PriorityQueue::default();
	// Older subscriptions win a full tie, so the tiebreak has to beat that.
	let mut video = queue.insert(Priority::new(0, 1, 9).with_publisher(20));
	let mut audio = queue.insert(Priority::new(0, 2, 1).with_publisher(40));
	let mut urgent = queue.insert(Priority::new(1, 3, 1).with_publisher(i8::MIN));

	assert_eq!(urgent.current(), 0, "subscriber priority dominates");
	assert_eq!(audio.current(), 1, "a higher publisher priority wins the tie");
	assert_eq!(video.current(), 2);
}

#[test]
fn test_track_priority_overrides_group() {
	let queue = PriorityQueue::default();

	// Lower track priority but higher group
	let mut low_track_high_group = queue.insert(live(-78, 1000));
	// Higher track priority but lower group
	let mut high_track_low_group = queue.insert(live(127, 1));

	// Track priority should take precedence
	assert_eq!(high_track_low_group.current(), 0);
	assert_eq!(low_track_high_group.current(), 1);
}

#[test]
fn test_removal_of_highest_priority() {
	let queue = PriorityQueue::default();

	let mut first = queue.insert(live(127, 0));
	let mut second = queue.insert(live(-28, 0));

	assert_eq!(first.current(), 0);
	assert_eq!(second.current(), 1);

	// Drop highest priority item
	drop(first);

	// Second should become index 0
	assert_eq!(second.current(), 0);
}

#[test]
fn test_removal_of_lowest_priority() {
	let queue = PriorityQueue::default();

	let mut first = queue.insert(live(127, 0));
	let mut second = queue.insert(live(-28, 0));

	assert_eq!(first.current(), 0);
	assert_eq!(second.current(), 1);

	// Drop lowest priority item
	drop(second);

	// First should remain at index 0
	assert_eq!(first.current(), 0);
}

#[test]
fn test_many_items_with_same_priority() {
	let queue = PriorityQueue::default();

	// Insert items from high to low group
	let mut handles: Vec<_> = (0..10).rev().map(|i| queue.insert(live(-28, i))).collect();

	// Highest group (9, at handles[0]) should be at index 0
	assert_eq!(handles[0].current(), 0);

	// All items should have valid indices
	for handle in handles.iter_mut() {
		assert!(handle.current() < 10);
	}
}

#[test]
fn test_max_priority_value_overflow() {
	let queue = PriorityQueue::default();

	// Insert more than 255 items (insert high to low so first item is highest priority)
	let mut handles: Vec<_> = (0..300).rev().map(|i| queue.insert(live(-28, i))).collect();

	// Highest priority item (group=299, handles[0]) should be at index 0
	assert_eq!(handles[0].current(), 0);

	// Items beyond index 255 should report u8::MAX
	let mut low_priority_count = 0;
	for handle in handles.iter_mut() {
		if handle.current() == u8::MAX {
			low_priority_count += 1;
		}
	}
	assert!(low_priority_count > 0, "Should have some items beyond u8::MAX index");
	assert_eq!(low_priority_count, 45, "Exactly 45 items should overflow (300-255)");
}

#[test]
fn test_complex_ordering() {
	let queue = PriorityQueue::default();

	// Mix of different track priorities and groups
	let mut high_track_high_group = queue.insert(live(127, 10));
	let mut high_track_low_group = queue.insert(live(127, 1));
	let mut mid_track_high_group = queue.insert(live(-28, 5));
	let mut mid_track_low_group = queue.insert(live(-28, 1));
	let mut low_track_high_group = queue.insert(live(-78, 100));

	// Exact index mapping with sorted vec
	assert_eq!(high_track_high_group.current(), 0); // track=127, group=10
	assert_eq!(high_track_low_group.current(), 1); // track=127, group=1
	assert_eq!(mid_track_high_group.current(), 2); // track=-28, group=5
	assert_eq!(mid_track_low_group.current(), 3); // track=-28, group=1
	assert_eq!(low_track_high_group.current(), 4); // track=-78, group=100
}

#[kio::test]
async fn test_watch_notification_on_overflow_promotion() {
	let queue = PriorityQueue::default();

	// Fill vec to capacity
	let mut fillers: Vec<_> = (0..255).rev().map(|i| queue.insert(live(-28, i + 100))).collect();

	// This goes to overflow
	let mut overflow_item = queue.insert(live(-28, 50));
	assert_eq!(overflow_item.current(), u8::MAX);

	// Spawn task to wait for promotion from overflow
	let task = kio::clock::sim::spawn(async move { overflow_item.next().await });

	// Give the task time to start waiting
	kio::clock::sleep(std::time::Duration::from_millis(10)).await;

	// Drop highest priority item, which should promote from overflow
	fillers.remove(0);

	// Task should complete with new priority (not u8::MAX anymore)
	let result = task.await.unwrap();
	assert!(result < u8::MAX, "Should be promoted from overflow");
}

#[test]
fn test_interleaved_insertions_and_removals() {
	let queue = PriorityQueue::default();

	let mut h1 = queue.insert(live(72, 0));
	let h2 = queue.insert(live(22, 0));
	let mut h3 = queue.insert(live(-28, 0));

	// h1 has highest priority
	assert_eq!(h1.current(), 0);

	drop(h2);

	// h1 should still be at top
	assert_eq!(h1.current(), 0);
	// h3 should have moved up
	assert!(h3.current() < 2);

	let mut h4 = queue.insert(live(122, 0));

	// h4 has highest priority now
	assert_eq!(h4.current(), 0);
	// h1 should have shifted to index 1
	assert_eq!(h1.current(), 1);

	drop(h4);

	// h1 should be back at top
	assert_eq!(h1.current(), 0);
}

#[test]
fn test_removal_updates_siblings() {
	let queue = PriorityQueue::default();

	let mut top = queue.insert(live(127, 0));
	let middle = queue.insert(live(-28, 0));
	let mut last = queue.insert(live(-28, 0));

	assert_eq!(top.current(), 0);

	drop(middle);

	// The top stays at 0 and the item behind the removed one shifts up.
	assert_eq!(top.current(), 0);
	assert_eq!(last.current(), 1);
}

#[test]
fn test_order_maintained_after_removal() {
	let queue = PriorityQueue::default();

	// Insert in random order
	let mut handles = vec![
		queue.insert(live(-28, 5)),
		queue.insert(live(72, 3)),
		queue.insert(live(-78, 10)),
		queue.insert(live(72, 8)),
		queue.insert(live(-28, 1)),
	];

	// Verify highest priority is at index 0
	// track=72, group=8 should be highest
	assert_eq!(handles[3].current(), 0);

	// Remove highest priority
	drop(handles.remove(3));

	// Next highest should now be at 0 (track=72, group=3)
	assert_eq!(handles[1].current(), 0);
}

#[kio::test]
async fn test_notification_on_demotion_to_overflow() {
	let queue = PriorityQueue::default();

	// Fill vec to capacity - 1
	let _fillers: Vec<_> = (0..254).map(|i| queue.insert(live(-28, i + 100))).collect();

	// Insert one more that will be at the edge
	let mut at_edge = queue.insert(live(-28, 50));
	assert_eq!(at_edge.current(), 254);

	// Spawn task to wait for demotion notification
	let task = kio::clock::sim::spawn(async move { at_edge.next().await });

	kio::clock::sleep(std::time::Duration::from_millis(10)).await;

	// Insert very high priority item, kicking at_edge to overflow
	let _high = queue.insert(live(127, 1000));

	let new_priority = task.await.unwrap();
	assert_eq!(new_priority, u8::MAX, "Should be demoted to overflow");
}

#[test]
fn test_steer_track_reorders() {
	let queue = PriorityQueue::default();

	// Subscription 1 (track=127), Subscription 2 (track=-73)
	let mut s1_g1 = queue.insert(live(127, 1));
	let mut s1_g2 = queue.insert(live(127, 2));
	let mut s2_g1 = queue.insert(live(-73, 1));
	let mut s2_g2 = queue.insert(live(-73, 2));

	assert_eq!(s1_g2.current(), 0); // s1 highest
	assert_eq!(s1_g1.current(), 1);
	assert_eq!(s2_g2.current(), 2); // s2 lowest
	assert_eq!(s2_g1.current(), 3);

	// Swap track priorities for each handle individually.
	s1_g1.steer(-73, Order::Descending);
	s1_g2.steer(-73, Order::Descending);
	s2_g1.steer(127, Order::Descending);
	s2_g2.steer(127, Order::Descending);

	assert_eq!(s2_g2.current(), 0); // s2 now highest
	assert_eq!(s2_g1.current(), 1);
	assert_eq!(s1_g2.current(), 2); // s1 now lowest
	assert_eq!(s1_g1.current(), 3);
}

#[kio::test]
async fn test_steer_track_notifies_other_handles() {
	let queue = PriorityQueue::default();

	// h_low at index 1, will be promoted to 0 when h_high is demoted.
	let mut h_high = queue.insert(live(127, 1));
	let mut h_low = queue.insert(live(-78, 1));

	assert_eq!(h_low.current(), 1);

	// Wait for a change notification on h_low while another handle's steer runs.
	let task = kio::clock::sim::spawn(async move { h_low.next().await });
	kio::clock::sleep(std::time::Duration::from_millis(10)).await;

	// Demote h_high below h_low.
	h_high.steer(-118, Order::Descending);

	let new_priority = task.await.unwrap();
	assert_eq!(new_priority, 0, "h_low should be promoted to the top");
}

#[test]
fn test_steer_track_self() {
	let queue = PriorityQueue::default();

	let mut h_high = queue.insert(live(127, 1));
	let mut h_mid = queue.insert(live(-28, 1));
	let mut h_low = queue.insert(live(-78, 1));

	assert_eq!(h_high.current(), 0);
	assert_eq!(h_mid.current(), 1);
	assert_eq!(h_low.current(), 2);

	// Demote h_high below the others.
	h_high.steer(-118, Order::Descending);

	assert_eq!(h_mid.current(), 0);
	assert_eq!(h_low.current(), 1);
	assert_eq!(h_high.current(), 2);
}

#[test]
fn test_steer_track_swaps_demoted_vec_item_with_overflow() {
	let queue = PriorityQueue::default();

	// Fill vec with 255 items at track=-28, groups 1..=255.
	// f1 (group=1) is the vec tail (lowest priority of the fillers).
	let mut fillers: Vec<_> = (1..=255u64).map(|g| queue.insert(live(-28, g))).collect();

	// Insert a higher-track item; this kicks f1 out of vec into overflow.
	let mut top = queue.insert(live(72, 0));
	assert_eq!(top.current(), 0);
	assert_eq!(fillers[0].current(), u8::MAX, "f1 was kicked into overflow");

	// Lower top's track below every filler. Without the swap, top would land
	// in vec at the tail while f1 stays in overflow despite having higher
	// priority, breaking the "every overflow item < every vec item" invariant.
	top.steer(-128, Order::Descending);

	assert!(fillers[0].current() < u8::MAX, "f1 should be promoted back into vec");
	assert_eq!(top.current(), u8::MAX, "demoted top should land in overflow");
}

#[test]
fn test_steer_track_lowered_within_vec_no_overflow_disruption() {
	let queue = PriorityQueue::default();

	// Three items, all in vec; no overflow involvement.
	let mut a = queue.insert(live(72, 0));
	let mut b = queue.insert(live(-28, 0));
	let mut c = queue.insert(live(-78, 0));
	assert_eq!(a.current(), 0);
	assert_eq!(b.current(), 1);
	assert_eq!(c.current(), 2);

	// Lowering A's priority below B but above C should leave A at index 1.
	a.steer(-53, Order::Descending);
	assert_eq!(b.current(), 0);
	assert_eq!(a.current(), 1);
	assert_eq!(c.current(), 2);
}

#[test]
fn test_remove_promotes_highest_priority_overflow_item() {
	let queue = PriorityQueue::default();

	// Fill vec to capacity with track=72.
	let fillers: Vec<_> = (100..355u64).map(|g| queue.insert(live(72, g))).collect();

	// Three overflow items with distinct priorities (same track, different groups).
	let mut low = queue.insert(live(-28, 1));
	let mut mid = queue.insert(live(-28, 2));
	let mut high = queue.insert(live(-28, 3));
	assert_eq!(low.current(), u8::MAX);
	assert_eq!(mid.current(), u8::MAX);
	assert_eq!(high.current(), u8::MAX);

	// Drop every vec item; overflow items must move into vec in priority order
	// (highest first).
	drop(fillers);

	assert_eq!(
		high.current(),
		0,
		"highest-priority overflow item should land at index 0"
	);
	assert_eq!(mid.current(), 1);
	assert_eq!(low.current(), 2);
}

#[kio::test]
async fn test_steer_track_notifies_swapped_overflow_item() {
	let queue = PriorityQueue::default();

	// Fill vec, then insert top, kicking f1 (filler at group=1) into overflow.
	let mut fillers: Vec<_> = (1..=255u64).map(|g| queue.insert(live(-28, g))).collect();
	let mut top = queue.insert(live(72, 0));
	assert_eq!(top.current(), 0);

	// Take ownership of f1 so we can await its promotion notification.
	let mut f1 = fillers.remove(0);
	assert_eq!(f1.current(), u8::MAX);

	let task = kio::clock::sim::spawn(async move { f1.next().await });
	kio::clock::sim::yield_now().await;

	// Demoting top below every filler swaps it with f1 in overflow.
	top.steer(-128, Order::Descending);

	let promoted = task.await.unwrap();
	assert!(promoted < u8::MAX, "f1 should be notified of promotion");
}
